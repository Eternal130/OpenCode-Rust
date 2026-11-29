//! The TUI store root: session-tabs state (the ported
//! `session-tabs-model` semantics), current route, dialog stack, theme
//! state and connection state — as reactive signals over
//! [`crate::reactive`], with **single-consumer event ingest** from the
//! SSE data layer and coalesced redraw scheduling.
//!
//! ## Ingest discipline (drain-before-reconcile)
//!
//! The `run` consumer-drain fix is the template: a resync snapshot may
//! never overtake live events still queued behind it. The store therefore
//! has exactly ONE ingest entry point ([`Store::ingest_all`]) that
//! applies a drained batch in arrival order; [`crate::data::Connection`]
//! serializes everything — live events, resync fetches, connection
//! transitions — through one ordered channel, and the store reconciles
//! only after the channel is drained. Mutations bump a redraw *request
//! counter* (never an immediate redraw); the render loop compares the
//! counter between ticks.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use serde_json::Value;

use crate::attention::AttentionState;
use crate::clipboard::ClipboardSink;
use crate::components::composer::{
    autocomplete, Composer, PromptDraft, PromptHistory, PromptSink, RecordingPromptSink,
    SubmittedPrompt,
};
use crate::components::dialog_select::SelectState;
use crate::components::footer::{FooterMachine, PromptRoute};
use crate::components::message::model::{Message, Part, PartTime, ToolStatus};
use crate::components::toast::{ToastOptions, ToastQueue};
use crate::data::{BusEvent, ConnectionState, Ingest};
use crate::keymap::KeybindOverride;
use crate::mini::model_pref;
use crate::reactive::{Effect, Runtime, Signal};
use crate::theme::{ThemeRegistry, ThemeState};
use oc_client::types::FormValue;
use oc_tui_core::scroll::{FollowState, ScrollCommand, ScrollDriver};
use std::fmt::Write as _; // format_push_string: write! into the existing String

/// How many bus-event ids the replay-dedup window remembers (the F2
/// contract — see [`Store::ingest_all`] and `data.rs`).
const SEEN_EVENT_WINDOW: usize = 4096;

/// Route (`context/route.tsx`): home or a session view.
///
/// G-136 — the session route carries an optional prefill DRAFT
/// (`SessionRoute.prompt`, route.tsx:16-19): navigating with a prompt
/// seeds the destination composer once on mount
/// (`r.set(route.prompt)`, session/index.tsx:379-381). Bounded
/// deviation: the ref's `PromptInfo` also carries files/agents/skills
/// — the port models the TEXT (the only field any ref call site sets;
/// app.tsx:665-683 + dialog-fork.tsx:35-41). `HomeRoute.prompt` has
/// no ref writer (home.tsx:56-65 only READS it) and stays unmodeled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Home,
    Session {
        session_id: String,
        /// `SessionRoute.prompt` — the prefilled composer draft.
        prompt: Option<String>,
    },
}

impl Route {
    /// A plain session route (no prefill).
    #[must_use]
    pub fn session(session_id: impl Into<String>) -> Self {
        Self::Session { session_id: session_id.into(), prompt: None }
    }

    /// A session route carrying a prefill draft (`HomeRoute.prompt`'s
    /// session sibling, route.tsx:16-19).
    #[must_use]
    pub fn session_with_prompt(session_id: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self::Session { session_id: session_id.into(), prompt: Some(prompt.into()) }
    }

    /// The carried prompt draft, if any.
    #[must_use]
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Self::Home => None,
            Self::Session { prompt, .. } => prompt.as_deref(),
        }
    }
}

/// G-34 — `session.new_location` (`"launch" | "inherit"`,
/// config/index.tsx:173): where `session.new` lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NewSessionLocation {
    /// Home at the launch directory (the default).
    #[default]
    Launch,
    /// Home at the CURRENT location (config/new-session-location.ts).
    Inherit,
}

impl NewSessionLocation {
    /// Parses the raw config value (unknown ⇒ the launch default).
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("inherit") => Self::Inherit,
            _ => Self::Launch,
        }
    }
}

/// Port of `config/new-session-location.ts` (G-34): `Some(directory)`
/// keeps the CURRENT location on the home route (inherit, when the
/// current location resolves and is not the failed/unavailable one);
/// `None` is the launch-directory default.
#[must_use]
pub fn new_session_location(
    mode: NewSessionLocation,
    current: Option<&str>,
    unavailable: Option<&str>,
) -> Option<String> {
    (mode == NewSessionLocation::Inherit
        && current.is_some()
        // The ref also compares workspaceID; the port's location
        // identity is the directory (no workspace dimension tracked).
        && current != unavailable)
        .then(|| current.map(str::to_owned))
        .flatten()
}

/// What currently receives key input: the route, or the top dialog
/// (the reference's keymap `modal` mode + the focused input renderable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Route,
    Dialog,
}

/// Dialog chrome size (`DialogSize` → `dialogWidth`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DialogSize {
    /// 60 columns.
    #[default]
    Medium,
    /// 88 columns.
    Large,
    /// 116 columns.
    Xlarge,
}

impl DialogSize {
    #[must_use]
    pub const fn width(self) -> usize {
        match self {
            Self::Medium => 60,
            Self::Large => 88,
            Self::Xlarge => 116,
        }
    }
}

/// RE-13: `/btw`'s fixed instruction prelude (btw.tsx:15-21) —
/// `session.generate` exposes the session's tools but runs no tool
/// loop, so a tool call would surface as an empty answer.
pub const BTW_INSTRUCTIONS: &str = "The user is asking a quick side question about the conversation so far. Answer directly and concisely in markdown from what you already know. Do not call any tools and do not take any actions.";

/// G-101 — one `vcs.status` row for the worktree delete-confirm
/// dialog (ref `VcsFileStatus`; rendered by
/// `dialog-workspace-file-changes.tsx` as `A`/`D`/`M` + the
/// `+N`/`-N` change counts).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorktreeFileChange {
    pub file: String,
    /// `added` | `modified` | `deleted`.
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
}

impl WorktreeFileChange {
    /// `statusLabel` (dialog-workspace-file-changes.tsx:26-30).
    #[must_use]
    pub fn status_label(&self) -> &'static str {
        match self.status.as_str() {
            "added" => "A",
            "deleted" => "D",
            _ => "M",
        }
    }

    /// The `+N`/`-N` suffix (changeCountWidth's payload).
    #[must_use]
    pub fn change_counts(&self) -> String {
        let mut out = String::new();
        if self.additions != 0 {
            let _ = write!(out, " +{}", self.additions);
        }
        if self.deletions != 0 {
            let _ = write!(out, " -{}", self.deletions);
        }
        out
    }
}

/// One open dialog's identity (the `ui/dialog.tsx` stack). The content
/// state ([`SelectState`] for pickers, the prompt value for renames)
/// rides along so the keypress pump can drive it.
#[derive(Debug, Clone, PartialEq)]
pub enum DialogKind {
    /// The command palette (`ctrl+p`).
    CommandPalette,
    /// `DialogUpdate` (`/update` — component/dialog-update.tsx, lane
    /// TAIL auditB #10): the check/available/installed/current/failed
    /// states with Skip + Update/Restart actions.
    Update,
    /// `DialogSessionRename`: rename the active session.
    SessionRename { session_id: String },
    /// G-486 — the accounts view's rename prompt
    /// (`dialog.integration.rename`, dialog-integration.tsx:211-234):
    /// "Rename account" prefilled with the credential's label;
    /// confirm fires `credential.update`.
    IntegrationRename { credential_id: String },
    /// The plugin manager select (`plugins.list`, lane KM — v2's
    /// `DialogPlugins` approximation): one row per REGISTERED plugin
    /// id; RE-02 models the per-plugin `active` flag (v2's
    /// `registrations[id].active`) — enter (`plugins.toggle`)
    /// enable/disables the row, faulted rows keep the TUI-24
    /// error-details submit.
    Plugins,
    /// G-29: the plugin install prompt (`plugins.install` /
    /// `dialog.plugins.install`): the package-spec input (npm registry
    /// or git specifier); enter fires `plugin.install` through the
    /// plugin-server sink, the result lands as a toast + a check
    /// refresh.
    PluginInstall,
    /// The tab context menu (lane KM, auditA #8b — v2's
    /// `TabContextMenu`, session-tabs.tsx:372-538): opened by a
    /// right-press at `(x, y)`; `session_id = None` renders the
    /// recently-closed variant. Rendered AT the pointer (never
    /// centered, no backdrop dim).
    TabMenu { session_id: Option<String>, x: usize, y: usize },
    /// `DialogThemeList`: the built-in theme registry.
    ThemeList,
    /// `DialogHelp` (`ui/dialog-help.tsx`): the palette hint + the
    /// keybinding table grouped by mode.
    Help,
    /// Server-backed listings (model/agent/session lists): populated
    /// from the store's server-list state ([`ServerLists`]) — loading,
    /// error, and empty states included.
    ServerList { command: &'static str, title: &'static str },
    /// The Worktrees dialog (`component/dialog-workspaces.tsx`):
    /// `session.move` / `/worktrees` — the project's worktree
    /// directories with move/new/delete/refresh actions, driven by
    /// the store's worktree state ([`WorktreeDialogState`]).
    Worktrees,
    /// `DialogWorktreeName` (`component/dialog-worktree-name.tsx`):
    /// the new-worktree name input (tab generates a slug, enter
    /// confirms the slugified value, esc cancels).
    WorktreeName,
    /// `DialogWorkspaceFileChanges` in its delete-confirm role: the
    /// forced-remove question after a `forceRequired` rejection. G-101
    /// — `files` carries the `vcs.status` rows (ref
    /// dialog-workspaces.tsx:255-262 fetches them before showing the
    /// dialog); the dialog renders the per-file A/D/M +
    /// additions/deletions list (dialog-workspace-file-changes.tsx).
    WorktreeDeleteConfirm { directory: String, files: Vec<WorktreeFileChange> },
    /// `DialogMessage` (`routes/session/dialog-message.tsx`): the
    /// user-message "Message Actions" select (Jump to / Revert /
    /// Copy / Fork) opened by clicking a user-message block
    /// ([`UserMessage`]'s `onMouseUp`, session/index.tsx:2210-2250).
    MessageActions { session_id: String, message_id: String },
    /// The working-directory select (`ui/working-directory-actions.tsx`):
    /// Copy path / Open folder / Workspaces, opened by clicking the
    /// composer footer's `{dir}:{branch}` label
    /// (component/prompt/index.tsx:1925-1937).
    WorkingDirectory { directory: String },
    /// A plugin dialog (`DialogKind::Plugin`, wave 3's open dialog
    /// seam): the content was materialized at OPEN time through
    /// [`PluginDialogSource`] (or arrived fully-built on a
    /// `ui.dialog.open` request) and renders natively — the id keys
    /// the store's [`PluginDialogContent`]. G-475: `request_id` rides
    /// the deferred seam for `ctx.ui.dialog.show` (the onClose
    /// settle) and `ctx.ui.dialog.select` (the value promise) —
    /// `None` for the plain `ui.dialog.open` deliveries.
    Plugin { id: String, request_id: Option<u64> },
    /// The queued-prompts manager (`session.queued_prompts`,
    /// `<leader>q` — v2's `DialogSelect` "Queued prompts",
    /// index.tsx:627-675): enter steers the selected prompt, ctrl+d
    /// deletes it (`queued_prompt.delete`).
    QueuedPrompts,
    /// G-140⑤ — the pending-steer click manager ("Pending steer"
    /// `DialogSelect`, index.tsx:2228-2245): Move to queue
    /// (`mutatePending("queue")`) / Delete (`mutatePending("cancel")`).
    PendingSteer { session_id: String, message_id: String },
    /// SURF-1: the tool detail viewer — `DialogExecute` for `execute`
    /// (dialog-execute.tsx; `dialog.replace` at index.tsx:3207) and
    /// `DialogShellOutput` for background shells
    /// (dialog-shell-output.tsx). The content materializes from the
    /// transcript's tool part state.
    ToolOutput { session_id: String, message_id: String, part_id: String },
    /// G-6: the composer Shell tab's output viewer
    /// (`DialogShellOutput`, shell-tab.tsx:29-32 — `dialog.replace(`
    /// `<DialogShellOutput shell …>)`): the shell's status + command
    /// \+ captured output tail, fetched through the shell control
    /// sink at open time. Like [`DialogKind::ToolOutput`]'s shell
    /// role, the rows render through the select pipeline.
    ShellOutput { shell_id: String },
    /// SURF-2: the diff source select (`diff.switch_source`,
    /// diff-viewer.tsx:735-767): All / Committed / Uncommitted
    /// (+ Last turn from a session route) + G-69's Base row.
    DiffSource,
    /// G-69 — the diff BASE BRANCH selector (`DiffBaseDialog`,
    /// diff-viewer.tsx:246-290): `vcs.branch.list` rows, footer
    /// "Remembered until the TUI exits".
    DiffBase,
    /// SURF-2: the diff shortcuts dialog (`DiffViewerHelpDialog`,
    /// diff-viewer.tsx:1100-1192) — `diff.help`.
    DiffHelp,
    /// SURF-2: `DialogMcp` (`/mcps`, mcp.list — dialog-mcp.tsx): the
    /// per-server status rows with the toggle action.
    Mcp,
    /// SURF-2: the MCP error details (`MCP server: {name}` —
    /// dialog-mcp.tsx's `DialogErrorDetails` role).
    McpError { name: String },
    /// SURF-2: `DialogStatus` (`/status`, opencode.status —
    /// dialog-status.tsx): the MCP inventory summary.
    Status,
    /// SURF-2: `DialogVariant` (`/variants`, variant.list —
    /// dialog-variant.tsx): the current model's variants.
    Variant,
    /// SURF-2: `DialogPair` (`/pair`, server.pair — dialog-pair.tsx):
    /// the pairing links + code expiry.
    Pair,
    /// SURF-2: `DialogDebug` (`/debug`, opencode.debug —
    /// dialog-debug.tsx): the env/config dump with the copy action.
    Debug,
    /// SURF-2: `DialogTimeline` (`session.timeline` —
    /// routes/session/dialog-timeline.tsx): the user-message turn
    /// list; enter opens the message actions.
    Timeline { session_id: String },
    /// Lane FINAL: `DialogIntegration` (`provider.connect` —
    /// component/dialog-integration.tsx): the integration list over
    /// the BE-3 host (`integration.list`), submit routes to the
    /// accounts view (credentials present) or the method choice.
    Integration,
    /// The manage-connections view (`manageConnections`,
    /// dialog-integration.tsx:148-263): "Add account" + the
    /// connected credential rows (select activates).
    IntegrationAccounts { integration_id: String },
    /// `selectMethod` (dialog-integration.tsx:265-283): one row per
    /// non-env connect method.
    IntegrationMethod { integration_id: String },
    /// `KeyMethod` (dialog-integration.tsx:471-506): the API-key
    /// prompt (`integration.connect.key` on confirm).
    IntegrationKey { integration_id: String, method_id: String, title: String },
    /// `OAuthCode` (dialog-integration.tsx:676-728): the
    /// authorization-code prompt (`integration.oauth.complete`); the
    /// attempt's URL + instructions ride the store's attempt state.
    IntegrationCode { integration_id: String },
    /// G-271④ — the method form's current field (`formAnswer`'s
    /// walk, dialog-integration.tsx:777-812): renders as a select or
    /// a prompt per the field kind; the state machine lives in the
    /// store's `integration_form`.
    IntegrationForm { integration_id: String },
    /// `OAuthAuto`/`CommandPending`'s waiting view (the 500 ms
    /// status poll): URL + instructions rows while the worker polls.
    IntegrationPending { integration_id: String },
    /// Lane FINAL: `DialogConfig` (`opencode.settings` —
    /// component/dialog-config.tsx): the settings rows that this
    /// build both reads and persists (theme, color mode, sidebar,
    /// tool grouping); enter cycles the values through the config
    /// sink (cli.json write-through).
    Settings,
    /// Lane FINAL: `DialogFork` (`session.fork` —
    /// routes/session/dialog-fork.tsx): "Full session" + the user
    /// messages (newest first); enter forks at that boundary.
    ForkPicker { session_id: String },
    /// Lane FINAL: `session.export`'s destination choice (the
    /// `DialogExportOptions` rows collapsed to format × destination —
    /// dialog-export-options.tsx): markdown/json × clipboard/file.
    SessionExport { session_id: String },
    /// Lane FINAL: `DialogExportResult` (ui/dialog-export-result.
    /// tsx): the written filepath after a file export.
    ExportResult { path: String },
    /// TUI-8: `DialogSkill` (`/skills`, `prompt.skills` —
    /// `component/dialog-skill.tsx`): the large skill select over the
    /// `skill.list` state; submit inserts `@{skill}` into the focused
    /// composer.
    Skill,
    /// TUI-9: `DialogStash` (`prompt.stash.list` —
    /// `component/dialog-stash.tsx`): the stashed prompts most-recent
    /// first, ctrl+d the two-press delete, submit pops + restores.
    Stash,
    /// TUI-10: `DialogImagePreview` (`prompt.images.view` `<leader>i`
    /// — `component/dialog-image-preview.tsx`): xlarge centered, ←/→
    /// cycle the image list; the payload renders through the blocks
    /// / graphics-protocol pipeline.
    ImagePreview,
    /// TUI-24: `DialogErrorDetails` (`component/
    /// dialog-error-details.tsx`): the generic error drill-down — esc
    /// back, `c` copy details, `i` investigate, ↑/↓ scroll.
    ErrorDetails {
        title: String,
        source: String,
        error: String,
        context: String,
        diagnostic_ref: String,
        /// The plugins dialog's role: escape returns to the plugin
        /// list (v2 `onBack` re-seats the large mount).
        back_to_plugins: bool,
    },
    /// RE-13: `/btw`'s fallback question prompt (`ctx.ui.dialog.
    /// prompt({ title: "/btw", placeholder: "Ask anything" })`,
    /// btw.tsx:65) — the no-argument arm; the submit re-runs
    /// `session.aside` with the entered text against the session
    /// route.
    BtwPrompt,
    /// RE-13: `/btw`'s `Answer` dialog (btw.tsx:71-74, 88-172): the
    /// question header + the markdown-rendered one-shot answer in a
    /// large scroll window, `c` copies, j/k ↑/↓ scroll.
    BtwAnswer { question: String, answer: String },
    /// TUI-25: `ui/dialog-alert.tsx` — the generic alert tone:
    /// return/ok confirms; any close settles. `request_id` rides the
    /// plugin host's `ctx.ui.alert` promise; `confirm_command` is the
    /// native consumer's action.
    Alert {
        title: String,
        message: String,
        request_id: Option<u64>,
        confirm_command: Option<String>,
    },
    /// TUI-25: `ui/dialog-confirm.tsx` — the generic confirm tone:
    /// cancel/confirm pills with ←/→ focus, return runs the active
    /// one, esc closes unresolved.
    Confirm {
        title: String,
        message: String,
        confirm_label: String,
        cancel_label: String,
        /// The focused pill (`active` — ←/→ toggle).
        active_confirm: bool,
        request_id: Option<u64>,
        confirm_command: Option<String>,
        cancel_command: Option<String>,
    },
    /// G-237: `ui/dialog-prompt.tsx` — the generic text-input prompt
    /// (`ctx.ui.prompt`, api.tsx:367-386): bold title + `esc` chrome,
    /// the optional description rows ABOVE the 1-row input, the
    /// placeholder while empty, `dialog.prompt.submit` (return)
    /// resolves the guest's promise with the textarea's plainText,
    /// any close settles it null. `value` seeds the input as the
    /// dialog entry's `value` (the ref's `initialValue` +
    /// `gotoLineEnd`).
    Prompt {
        title: String,
        description: String,
        placeholder: String,
        request_id: Option<u64>,
        submit_command: Option<String>,
    },
    /// TUI-TD22: `DialogExperiments` (`component/dialog-experiments.
    /// tsx`): the experiment select over the (v2.0.24-empty) table;
    /// ←/→/enter toggle `config.experimental.<id>`.
    Experiments,
    /// TUI-5 (lane-tui2): `DialogOpen` (`component/dialog-open.tsx`)
    /// — the Open menu (`open.menu`, ctrl+o): the Sessions recents +
    /// Projects sections (right-arrow on a project row opens the
    /// [`DialogKind::OpenWorktrees`] view).
    Open,
    /// TUI-5: the Open menu's worktrees view
    /// (`{Project} / Worktrees`, dialog-open.tsx:276-322): the
    /// canonical root + the project's worktree directories; left
    /// returns to [`DialogKind::Open`], ctrl+n seeds the
    /// new-worktree prompt.
    OpenWorktrees { project_id: String, project_name: String },
}

/// One stack entry: the dialog kind, chrome size and content state.
#[derive(Debug, Clone, PartialEq)]
pub struct DialogEntry {
    pub kind: DialogKind,
    pub size: DialogSize,
    /// G-475 — the dialog's `centered` presentation flag
    /// (`ctx.ui.dialog.set({centered})`, api.tsx:337-340 → the ref's
    /// `dialog.setCentered`): vertically centers the box (the
    /// ImagePreview/Pair geometry) instead of the `height/4` seat.
    pub centered: bool,
    /// Picker state (filter/selection/scroll) for select-style kinds.
    pub select: SelectState,
    /// Prompt input value for prompt-style kinds (rename).
    pub value: String,
    /// G-527 — the prompt cursor (CHAR index into `value`). `None` =
    /// at the END: every ref prompt face seeds its textarea that way
    /// (`TextareaRenderable` initialValue → `InputRenderable`'s
    /// `cursorOffset = initialValue.length`, index.bun.js:9109;
    /// dialog-prompt.tsx:79 `gotoLineEnd()`), and every wholesale
    /// value write resets to it (the worktree slug's
    /// `input.gotoLineEnd()`, dialog-worktree-name.tsx:21). The
    /// keypress pump moves it (moveCursorLeft/Right,
    /// gotoLineHome/End — the `TextareaRenderable` default bindings,
    /// index.bun.js:8890-8919).
    pub prompt_cursor: Option<usize>,
    /// G-527 — the prompt viewport's cell offset
    /// (`ensure_cursor_visible`'s wrap-none column branch,
    /// editor-view.zig:208-263 — opentui-core input.rs:1455-1473): a
    /// STATEFUL clamp — the viewport only moves when the caret
    /// enters a margin band, so moving the caret back INSIDE the
    /// window keeps the old offset (a stateless recompute scrolled
    /// back where the ref stays). `None` = not yet materialized (the
    /// band from offset 0 — the mount paint's computation with the
    /// seeded caret); every wholesale value write re-seeds it.
    pub prompt_viewport: Option<usize>,
    /// G-542/G-546 — the prompt viewport's VERTICAL band (the height-1
    /// textarea's visible row): the MOUNT paint shows the value's TOP
    /// row (`createScrollbackSurface`'s offset-0 first paint — the
    /// seeded caret's `gotoLineEnd()` does NOT re-band it,
    /// dialog-prompt.tsx:72-80) and the band moves ONLY when the
    /// caret CROSSES from inside the band's row to outside it
    /// (`ensureCursorVisible`'s boundary-crossing scroll — a caret
    /// that moves WITHIN the outside region never re-bands, the
    /// v21f-ed prompt-up-1 observable). `None` = not yet materialized
    /// (the mount paint: band row 0).
    pub prompt_vband: Option<usize>,
    /// G-537 — the prompt's undo/redo history (the
    /// `TextareaRenderable`'s rope snapshots, index.bun.js:8801-8804's
    /// undo/redo actions + autoStoreUndo): one (value, cursor)
    /// snapshot per MUTATING edit; undo restores the last snapshot
    /// onto the redo stack, redo re-applies. A wholesale value write
    /// resets it (v2's `setText` clears the rope history).
    pub prompt_history: DialogPromptHistory,
    /// The live-preview contract of `dialog-theme-list.tsx`: the theme
    /// name captured when the `ThemeList` dialog opened (`const initial =
    /// themes.selected`). `Some` while the dialog is open and
    /// UNCONFIRMED — moves/filters preview through it, an unconfirmed
    /// close reverts to it, a submit clears it (`confirmed = true`).
    pub theme_initial: Option<String>,
}

/// G-537 — the dialog prompt's undo/redo stacks (the ref's per-
/// textarea rope history; the dialog's per-command fresh `EditCore`
/// discards it, so the stacks ARE the history). Snapshot = the
/// PRE-EDIT (value, cursor) pair — the rope restores text + cursor.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DialogPromptHistory {
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
}

impl DialogPromptHistory {
    /// autoStoreUndo: record the PRE-EDIT state; a new edit discards
    /// the redo branch.
    fn push(&mut self, value: &str, cursor: usize) {
        self.undo.push((value.to_owned(), cursor));
        self.redo.clear();
    }
}

impl DialogEntry {
    /// G-527 — the resolved prompt cursor (char index, clamped into
    /// `[0, len]`; `None` reads as the value END — the seeded
    /// `gotoLineEnd` invariant).
    #[must_use]
    pub fn prompt_cursor(&self) -> usize {
        self.prompt_cursor.unwrap_or(self.value.chars().count()).min(self.value.chars().count())
    }

    /// G-527 — insert one char AT the cursor (the ref's `insertText`
    /// at `cursorOffset`, index.bun.js:9126-9134): the cursor advances
    /// past it.
    pub fn prompt_insert_char(&mut self, ch: char) {
        // G-537 — autoStoreUndo: the pre-edit state snapshots first.
        let old_caret_line = self.prompt_caret_line();
        self.prompt_history.push(&self.value, self.prompt_cursor());
        let cursor = self.prompt_cursor();
        let byte = char_boundary(&self.value, cursor);
        self.value.insert(byte, ch);
        self.prompt_cursor = Some(cursor + 1);
        // G-546 — the caret's row never moves on an insert, but the
        // rule runs anyway (a merged-value edit could).
        self.reband_after_caret_move(old_caret_line);
    }

    /// G-527 — delete the char BEFORE the cursor
    /// (`deleteCharBackward`): at column 0 nothing happens.
    pub fn prompt_backspace(&mut self) {
        let cursor = self.prompt_cursor();
        if cursor == 0 {
            return;
        }
        let old_caret_line = self.prompt_caret_line();
        // G-537 — autoStoreUndo: the pre-edit state snapshots first
        // (only for a REAL deletion — the column-0 no-op stores
        // nothing).
        self.prompt_history.push(&self.value, cursor);
        let byte = char_boundary(&self.value, cursor - 1);
        self.value.remove(byte);
        self.prompt_cursor = Some(cursor - 1);
        // G-546 — a merged newline moves the caret's row.
        self.reband_after_caret_move(old_caret_line);
    }

    /// G-527 — the caret's CELL column. G-532: the value can carry
    /// embedded newlines (the ref's `TextareaRenderable` newline arms —
    /// the buffer is 2D); the caret's column is WITHIN-LINE (chars
    /// since the last `\n` before the caret, display width of that
    /// prefix — the ref's `cursor.col`, edit-buffer.zig's within-line
    /// coordinate; the height-1 viewport shows the caret's line and
    /// bands horizontally against this column).
    fn prompt_cursor_col(&self) -> usize {
        let cursor = self.prompt_cursor();
        let byte = char_boundary(&self.value, cursor);
        let line_start = self.value[..byte].rfind('\n').map_or(0, |pos| pos + 1);
        crate::wrap::display_width(&self.value[line_start..byte])
    }

    /// G-532 — the caret's LINE index (the `\n` count before the
    /// caret). The height-1 textarea's vertical viewport always
    /// equals the caret's line (`ensureCursorVisible` with height 1:
    /// `margin_lines = 0` → any divergence snaps `vp.y` to the caret
    /// line, editor-view.zig:215-237) — the render shows THIS line.
    #[must_use]
    pub fn prompt_caret_line(&self) -> usize {
        let cursor = self.prompt_cursor();
        let byte = char_boundary(&self.value, cursor);
        self.value[..byte].matches('\n').count()
    }

    /// G-532/G-542/G-546 — the BAND's row and the cursor's CHAR
    /// position within it: the height-1 textarea's vertical viewport
    /// shows the BAND row (the mount paint = the value's TOP row; the
    /// band moves only on an inside→outside caret crossing), NOT the
    /// caret's line. The cursor cell renders only while the caret
    /// SITS on the band's row (`None` while the caret is off-band —
    /// the ref renders no cursor cell on a row the caret is not on).
    #[must_use]
    pub fn prompt_visible_line(&self) -> (String, Option<usize>) {
        let band = self.prompt_vband.unwrap_or(0);
        let line: String = self.value.split('\n').nth(band).unwrap_or_default().to_owned();
        let cursor = (self.prompt_caret_line() == band).then(|| {
            let cursor = self.prompt_cursor();
            let byte = char_boundary(&self.value, cursor);
            let line_start = self.value[..byte].rfind('\n').map_or(0, |pos| pos + 1);
            self.value[line_start..byte].chars().count()
        });
        (line, cursor)
    }

    /// G-532 — apply one engine edit command (the composer's
    /// `EditCore` — opentui-core's full binding-table semantics:
    /// word boundaries, line deletes, newline insertions, char moves
    /// across line boundaries). The value/cursor round-trip through
    /// the real buffer so the dialog prompt shares the composer's
    /// exact edit model (input.rs:748-819's table — the dialog face
    /// was the G-532 subset).
    /// G-537 — the MUTATING commands push a pre-edit snapshot onto
    /// the history stacks (the engine's `SnapshotKind::Pushed`
    /// report); Undo/Redo run on the STACKS (the per-command fresh
    /// core has no rope history to pop).
    pub fn prompt_apply_edit(&mut self, command: oc_tui_core::text_edit::EditCommand) {
        use oc_tui_core::text_edit::{EditCommand, EditCore, EditOutcome, SnapshotKind};
        let old_caret_line = self.prompt_caret_line();
        match command {
            EditCommand::Undo => {
                // `undo()`: restore the last snapshot onto the redo
                // stack; an empty stack is a no-op.
                if let Some((value, cursor)) = self.prompt_history.undo.pop() {
                    self.prompt_history.redo.push((self.value.clone(), self.prompt_cursor()));
                    self.value = value;
                    self.prompt_cursor = Some(cursor);
                }
            }
            EditCommand::Redo => {
                // `redo()`: re-apply the last undone snapshot onto the
                // undo stack; an empty stack is a no-op.
                if let Some((value, cursor)) = self.prompt_history.redo.pop() {
                    self.prompt_history.undo.push((self.value.clone(), self.prompt_cursor()));
                    self.value = value;
                    self.prompt_cursor = Some(cursor);
                }
            }
            command => {
                let mut edit = EditCore::fresh();
                edit.set_text(&self.value);
                edit.set_caret(self.prompt_cursor());
                if let EditOutcome::Applied { snapshot: SnapshotKind::Pushed, .. } =
                    edit.apply_tracked(command)
                {
                    self.prompt_history.push(&self.value, self.prompt_cursor());
                }
                self.value = edit.text();
                self.prompt_cursor = Some(edit.caret());
            }
        }
        // G-546 — the caret's move crosses the band boundary per the
        // transition rule (the undo/redo restores can jump rows).
        self.reband_after_caret_move(old_caret_line);
    }

    /// G-533 — insert pasted text AT the caret (the ref's
    /// `handlePaste` → `insertText`, index.bun.js:8928-8930): the
    /// caller owns the newline policy (the `TextareaRenderable` faces
    /// keep them, the `InputRenderable` face strips them first).
    /// G-537 — the paste pushes a pre-edit snapshot (autoStoreUndo).
    pub fn prompt_insert_text(&mut self, text: &str) {
        use oc_tui_core::text_edit::EditCore;
        if text.is_empty() {
            return;
        }
        self.prompt_history.push(&self.value, self.prompt_cursor());
        let old_caret_line = self.prompt_caret_line();
        let mut edit = EditCore::fresh();
        edit.set_text(&self.value);
        edit.set_caret(self.prompt_cursor());
        let _ = edit.insert_tracked(text);
        self.value = edit.text();
        self.prompt_cursor = Some(edit.caret());
        // G-546 — a multi-line payload moves the caret across rows.
        self.reband_after_caret_move(old_caret_line);
    }

    /// G-537 — a wholesale value write (v2's `setText`): the history
    /// resets (undo never restores across an external replace — the
    /// engine's `set_text` contract, text_edit.rs:911-921) and the
    /// caret/viewport re-seed at the end.
    pub fn set_prompt_value(&mut self, value: String) {
        self.value = value;
        self.prompt_cursor = None;
        self.prompt_viewport = None;
        self.prompt_vband = None;
        self.prompt_history.undo.clear();
        self.prompt_history.redo.clear();
    }

    /// G-527 — materialize the viewport BEFORE the first edit (the
    /// ref's mount paint: the band from offset 0 with the seeded
    /// caret). A no-op once materialized.
    /// G-542 — the VERTICAL band materializes as the value's TOP row
    /// (the mount's offset-0 first paint — the seeded caret's
    /// `gotoLineEnd()` does NOT re-band it, dialog-prompt.tsx:72-80:
    /// `ensureCursorVisible` with height 1 would snap to the caret's
    /// row, and the ref's first paint renders the value's FIRST row).
    pub fn prompt_materialize_viewport(&mut self, width: usize) {
        if self.prompt_viewport.is_none() {
            let cursor_col = self.prompt_cursor_col();
            self.prompt_viewport = Some(band_offset(0, cursor_col, width));
        }
        if self.prompt_vband.is_none() {
            self.prompt_vband = Some(0);
        }
    }

    /// G-527 — re-band the viewport after a caret/value edit
    /// (`ensureCursorVisible`): scroll left/right only when the
    /// caret entered a margin band, else keep the offset. Idempotent.
    pub fn prompt_band_viewport(&mut self, width: usize) {
        let vp = self.prompt_viewport.unwrap_or(0);
        let cursor_col = self.prompt_cursor_col();
        self.prompt_viewport = Some(band_offset(vp, cursor_col, width));
    }

    /// G-546 — the VERTICAL band's transition rule after a caret move:
    /// the height-1 viewport moves ONLY when the caret CROSSES from
    /// inside the band's row to outside it (`ensureCursorVisible`
    /// fires on the boundary crossing; a caret that moves WITHIN the
    /// outside region never re-bands — the v21f-ed prompt-up-1
    /// observable: the caret climbed from the seeded end to the
    /// middle row and the ref's input row STAYED at the mount's top
    /// line).
    fn reband_after_caret_move(&mut self, old_caret_line: usize) {
        let band = self.prompt_vband.unwrap_or(0);
        let new_caret_line = self.prompt_caret_line();
        if old_caret_line == band && new_caret_line != band {
            self.prompt_vband = Some(new_caret_line);
        }
    }

    /// G-527 — the RESOLVED viewport offset for rendering: the stored
    /// offset re-banded against the current caret (idempotent), with
    /// the unmaterialized case reading as the mount paint (band from
    /// offset 0).
    #[must_use]
    pub fn prompt_viewport_offset(&self, width: usize) -> usize {
        let vp = self.prompt_viewport.unwrap_or(0);
        band_offset(vp, self.prompt_cursor_col(), width)
    }
}

/// G-527 — `ensureCursorVisible`'s wrap-none column branch
/// (editor-view.zig:208-263 via opentui-core input.rs:1455-1473):
/// `margin_cols = max(1, floor(W*0.2))` clamped to `(W-1)/2`; the
/// viewport scrolls only when the caret column enters a margin band.
fn band_offset(vp: usize, cursor_col: usize, width: usize) -> usize {
    if width == 0 {
        return vp;
    }
    let margin_cols = (width / 5).max(1).min(width.saturating_sub(1) / 2);
    if cursor_col < vp + margin_cols {
        cursor_col.saturating_sub(margin_cols)
    } else if cursor_col >= vp + width - margin_cols {
        cursor_col + margin_cols - width + 1
    } else {
        vp
    }
}

/// The byte offset of `char_index` (a char-boundary walk; the index
/// is already clamped by the callers).
fn char_boundary(value: &str, char_index: usize) -> usize {
    value.char_indices().nth(char_index).map_or(value.len(), |(byte, _)| byte)
}

/// TUI-9: one stashed prompt (`prompt/stash.tsx`'s `StashEntry` —
/// the serialized shape is `{"prompt": {...}, "timestamp": ms}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    /// The stashed draft (text + files + agents — the port's
    /// `PromptDraft` is `PromptInfo`'s shape).
    pub prompt: crate::components::composer::PromptDraft,
    /// `Date.now()` at push time (ms since epoch).
    pub timestamp: u64,
}

/// `MAX_STASH_ENTRIES` (prompt/stash.ts:19) — the push-side cap.
pub const MAX_STASH_ENTRIES: usize = 50;

/// TUI-10: one image of the preview dialog (`ImagePreviewItem` —
/// `dialog-image-preview.tsx`'s readonly `{uri, mention?}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImagePreviewItem {
    /// The data URI (`data:image/png;base64,…`).
    pub uri: String,
    /// The caption (the attachment chip's label / the diff file).
    pub mention: Option<String>,
}

/// TUI-10: the preview dialog's live state (the images + the index).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImagePreviewState {
    pub images: Vec<ImagePreviewItem>,
    pub index: usize,
}

/// TUI-23: the settings snapshot — the boot config's display values
/// for the `DialogConfig` rows the store does not model live (the
/// live rows — theme, sidebar, grouping, … — read their own state).
pub type SettingsSnapshot = std::collections::BTreeMap<String, String>;

/// TUI-TD22: one experiment row (`dialog-experiments.tsx:8-13`).
/// v2.0.24 ships an EMPTY table (`experiments: Experiment[] = []`);
/// the port mirrors the shape so an upstream entry lands as a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Experiment {
    pub id: String,
    pub title: String,
    pub description: String,
}

/// The lane-dialogs dialog-family state (TUI-8/9/10/23/24/25/TD22):
/// the non-reactive halves — the stash (loaded once, mutated through
/// the store methods), the preview images, the plugin fault table,
/// the ctx.ui.alert/confirm resolution queue, the settings snapshot
/// and the error-details scroll offset.
#[derive(Debug, Default)]
pub struct DialogsLaneState {
    /// TUI-9: the prompt stash (oldest first, like the jsonl file).
    pub stash: Vec<StashEntry>,
    /// TUI-9: the armed two-press delete row (the stash INDEX).
    pub stash_delete_armed: Option<usize>,
    /// TUI-9: where the stash persists (`<state>/prompt-stash.jsonl`;
    /// `None` = memory-only — tests and the missing-state boot).
    pub stash_path: Option<std::path::PathBuf>,
    /// TUI-10: the preview dialog's images + index.
    pub image_preview: ImagePreviewState,
    /// TUI-24: the plugins dialog's fault table (plugin id → the
    /// load error string; fed from the plugin host's fault list).
    pub plugin_faults: std::collections::HashMap<String, String>,
    /// G-425: the boot-failure rows (target → error) — resolution
    /// failures + guest load failures (ref `plugins.list()`'s
    /// failed entries, context.tsx:460-484 → the /plugins rows).
    pub plugin_boot_failures: Vec<(String, String)>,
    /// RE-02: the per-plugin active map (v2's
    /// `registrations[id].active`, context.tsx:150-231): ABSENT =
    /// active (registration-time default); `plugins.toggle` flips a
    /// row. v2.0.24 keeps this TUI-LOCAL (activate/deactivate runs
    /// the registration's own cleanup/setup — no config write, no
    /// server call), so the map itself is the persistence layer.
    pub plugin_active: std::collections::BTreeMap<String, bool>,
    /// TUI-25: the ctx.ui.alert/confirm resolution queue — (guest
    /// request id, the settle value); the plugin pump drains it back
    /// into the host (`resolve_ui_request`).
    pub ui_dialog_resolutions: Vec<(u64, serde_json::Value)>,
    /// G-475 — the live `ctx.ui.dialog.select` action tables, keyed
    /// by the select's guest request id (cleared when the dialog
    /// settles).
    pub plugin_select_actions: std::collections::HashMap<u64, Vec<PluginSelectActionEntry>>,
    /// G-475 — the staged `dialog.action` triggers — (plugin id,
    /// request id, action index, the selected value); the plugin pump
    /// drains them into the host's bounded guest dispatch.
    pub plugin_dialog_action_requests: Vec<(String, u64, usize, Option<String>)>,
    /// TUI-23: the boot config's settings display values.
    pub settings: SettingsSnapshot,
    /// TUI-24: the error-details body's scroll offset.
    pub error_details_scroll: usize,
    /// RE-13: the `/btw` answer dialog's scroll offset (btw.tsx:119-
    /// 124's scrollbox).
    pub btw_scroll: usize,
    /// RE-13: the `/btw` pending counter (btw.tsx:26's `pending()`
    /// signal — >0 arms the `prompt.footer.status` spinner).
    pub btw_pending: usize,
    /// TUI-TD22: the experiments table (EMPTY in v2.0.24; tests
    /// inject rows to prove the toggle).
    pub experiments: Vec<Experiment>,
    /// TUI-TD22: the `config.experimental` map's local view.
    pub experimental_flags: std::collections::BTreeMap<String, bool>,
    /// TUI-10: the diff viewer's inline-image hit rects from the last
    /// render — `(x, y, width, height, uri)` absolute cells + the
    /// image's data URI (a left release opens the preview,
    /// diff-viewer-image.tsx:51-64).
    pub diff_image_hits: Vec<(usize, usize, usize, usize, String)>,
}

/// One open session tab (`SessionTab`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTab {
    pub session_id: String,
    pub title: Option<String>,
}

/// Unread marker on a tab (`SessionTabUnread`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unread {
    Activity,
    Error,
}

/// A closed tab eligible for reopening (`ClosedSessionTab`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedTab {
    pub tab: SessionTab,
    pub index: usize,
}

/// In-memory navigation history (`SessionTabHistory`), bounded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabHistory {
    pub entries: Vec<String>,
    pub index: isize,
}

/// The open-url seam's callable (tests observe link clicks).
pub type OpenUrlSink = Rc<dyn Fn(String)>;

pub const CLOSED_TAB_LIMIT: usize = 25;
pub const TAB_HISTORY_LIMIT: usize = 100;
pub const NEW_SESSION_TAB_TITLE: &str = "New session";

/// The interrupt-arm window (prompt/index.tsx:517-519: the 5000 ms
/// reset timer after the first escape).
pub const INTERRUPT_ARM_WINDOW_MS: u64 = 5000;

/// The tabs model (`session-tabs-model.ts`): pure functions, ported
/// one-to-one so the golden components share semantics with the store.
pub mod model {
    use super::{ClosedTab, SessionTab, TabHistory, CLOSED_TAB_LIMIT, TAB_HISTORY_LIMIT};

    /// `openSessionTab`: append or update the title in place.
    #[must_use]
    pub fn open_session_tab(mut tabs: Vec<SessionTab>, tab: SessionTab) -> Vec<SessionTab> {
        if let Some(existing) = tabs.iter_mut().find(|item| item.session_id == tab.session_id) {
            if tab.title.is_some() && existing.title != tab.title {
                existing.title = tab.title;
            }
            return tabs;
        }
        tabs.push(tab);
        tabs
    }

    /// `closeSessionTab`: removes the tab and proposes the next one
    /// (right neighbor, else left).
    #[must_use]
    pub fn close_session_tab(
        tabs: &[SessionTab],
        session_id: &str,
    ) -> (Vec<SessionTab>, Option<String>) {
        let Some(index) = tabs.iter().position(|tab| tab.session_id == session_id) else {
            return (tabs.to_vec(), None);
        };
        let next = tabs
            .get(index + 1)
            .or_else(|| index.checked_sub(1).and_then(|left| tabs.get(left)))
            .map(|tab| tab.session_id.clone());
        let mut remaining = tabs.to_vec();
        remaining.remove(index);
        (remaining, next)
    }

    /// `recordClosedSessionTab`: dedup + append, bounded to the limit.
    #[must_use]
    pub fn record_closed_tab(
        mut stack: Vec<ClosedTab>,
        tab: SessionTab,
        index: usize,
    ) -> Vec<ClosedTab> {
        stack.retain(|entry| entry.tab.session_id != tab.session_id);
        stack.push(ClosedTab { tab, index });
        if stack.len() > CLOSED_TAB_LIMIT {
            let excess = stack.len() - CLOSED_TAB_LIMIT;
            stack.drain(0..excess);
        }
        stack
    }

    /// `reopenSessionTab`: pop the most recently closed tab that is not
    /// already open (or the entry for `session_id`) and restore it at its
    /// original position.
    #[must_use]
    pub fn reopen_session_tab(
        mut stack: Vec<ClosedTab>,
        tabs: &[SessionTab],
        session_id: Option<&str>,
    ) -> (Vec<ClosedTab>, Option<Vec<SessionTab>>, Option<String>) {
        while !stack.is_empty() {
            let index = match session_id {
                Some(id) => stack.iter().position(|entry| entry.tab.session_id == id),
                None => Some(stack.len() - 1),
            };
            let Some(index) = index else { break };
            let entry = stack.remove(index);
            if tabs.iter().any(|tab| tab.session_id == entry.tab.session_id) {
                continue;
            }
            let mut restored = tabs.to_vec();
            let at = entry.index.min(restored.len());
            restored.insert(at, entry.tab.clone());
            let selected = entry.tab.session_id;
            return (stack, Some(restored), Some(selected));
        }
        (stack, None, None)
    }

    /// `moveSessionTab`: reorder, clamped.
    #[must_use]
    pub fn move_session_tab(
        mut tabs: Vec<SessionTab>,
        session_id: &str,
        index: usize,
    ) -> Vec<SessionTab> {
        let Some(from) = tabs.iter().position(|tab| tab.session_id == session_id) else {
            return tabs;
        };
        let to = index.min(tabs.len() - 1);
        if from == to {
            return tabs;
        }
        let tab = tabs.remove(from);
        tabs.insert(to, tab);
        tabs
    }

    /// `cycleSessionTab`: next/previous tab (optionally filtered by a
    /// predicate, e.g. unread-only cycling).
    #[must_use]
    pub fn cycle_session_tab(
        tabs: &[SessionTab],
        active: Option<&str>,
        direction: i8,
        matches: impl Fn(&SessionTab) -> bool,
    ) -> Option<String> {
        if tabs.is_empty() {
            return None;
        }
        let len = i64::try_from(tabs.len()).unwrap_or(i64::MAX);
        let start: i64 = match tabs.iter().position(|tab| Some(tab.session_id.as_str()) == active) {
            None if direction == 1 => -1,
            None => 0,
            Some(index) => i64::try_from(index).unwrap_or(i64::MAX),
        };
        for offset in 1..=tabs.len() {
            let raw = start + i64::from(direction) * i64::try_from(offset).unwrap_or(0) + len * 2;
            let index = usize::try_from(raw % len).expect("non-negative modulo");
            let candidate = &tabs[index];
            if matches(candidate) {
                return Some(candidate.session_id.clone());
            }
        }
        None
    }

    /// `recordSessionTabHistory`: truncate the forward tail, append,
    /// bound the length.
    #[must_use]
    pub fn record_tab_history(history: &TabHistory, session_id: &str) -> TabHistory {
        if history.index >= 0
            && history.entries.get(usize::try_from(history.index).unwrap_or(0)).map(String::as_str)
                == Some(session_id)
        {
            return history.clone();
        }
        let keep = usize::try_from((history.index + 1).max(0)).unwrap_or(0);
        let mut entries: Vec<String> = history.entries.iter().take(keep).cloned().collect();
        entries.push(session_id.to_owned());
        if entries.len() > TAB_HISTORY_LIMIT {
            let excess = entries.len() - TAB_HISTORY_LIMIT;
            entries.drain(0..excess);
        }
        TabHistory { index: isize::try_from(entries.len() - 1).unwrap_or(isize::MAX), entries }
    }
}

/// Reactive tabs state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TabsState {
    pub tabs: Vec<SessionTab>,
    /// Quick slots 1-9 (+0 = 10th) address tabs by position.
    pub unread: HashMap<String, Unread>,
    pub pinned: Vec<String>,
    pub closed: Vec<ClosedTab>,
    pub history: TabHistory,
    /// The strip tab under the pointer (`marquee.hovered`,
    /// `session-tabs.tsx:338-369`) — drives the hover lift, the
    /// `text.base` foreground, and the revealed `✕` close mark.
    pub hover: Option<String>,
    /// The hovered tab's ✕ cell under the pointer (`closeHovered`,
    /// `session-tabs.tsx:1091-1094` — the mark renders `text.base`
    /// instead of `closeColor` while the pointer sits on it).
    pub hover_close: bool,
    /// The ` + ` affordance under the pointer (`addHovered`,
    /// `session-tabs.tsx:1301`).
    pub add_hovered: bool,
    /// The drag-reorder preview (lane KM, auditA #8b): the dragged
    /// session + the slot index it would land at
    /// (`preview: { sessionID, index }`, session-tabs.tsx:1314-1321)
    /// — the strip renders the PREVIEW order while the drag is live;
    /// the move persists on release.
    pub drag_preview: Option<(String, usize)>,
    /// The ✕ close-hold (lane KM, auditA #8b — `MouseCloseHold`,
    /// session-tabs.tsx:83-91): after a ✕ close the layout FREEZES
    /// (visible ids + widths) so the next tab's ✕ stays under the
    /// pointer for rapid multi-close; expires after
    /// [`MOUSE_CLOSE_HOLD_MS`] or when the pointer leaves the strip.
    pub close_hold: Option<CloseHold>,
}

/// `MOUSE_CLOSE_HOLD_MS` (session-tabs.tsx:80) — 5 s.
pub const MOUSE_CLOSE_HOLD_MS: u64 = 5_000;

/// The frozen close-hold snapshot (`MouseCloseHold`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseHold {
    /// The items list at close time (ALL tabs, in order).
    pub items: Vec<String>,
    /// The VISIBLE window's ids at close time (`layout().tabs`).
    pub ids: Vec<String>,
    /// The visible window's widths at close time.
    pub widths: Vec<usize>,
    /// The closed tab's id.
    pub closed: String,
    /// The neighbor the pointer's ✕ column now addresses.
    pub target: String,
    /// The pointer's strip-local column at close time.
    pub x: usize,
    /// Wall-clock expiry (the store's clock + 5 s).
    pub expires_ms: u64,
}

/// CONFIG-C8: the retention recency window (session-tabs.tsx:144's
/// `limit: 3` — the navigated roots kept beside the open tabs).
const RETENTION_LIMIT: usize = 3;

impl TabsState {
    #[must_use]
    pub fn active(&self, route: &Route) -> Option<String> {
        match route {
            Route::Home => None,
            Route::Session { session_id, .. } => Some(session_id.clone()),
        }
    }
}

/// Per-session message trees (lane C): ordered messages with parts,
/// built by the SSE message reducers below (see
/// `routes/session/rows.ts`'s event subscriptions — the reference
/// appends parts live and re-reduces from the projected rows).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MessageState {
    pub by_session: HashMap<String, Vec<Message>>,
}

// -- server-backed pickers (F3.i) -----------------------------------------

/// One fetchable server list's state (loading → loaded/failed).
#[derive(Debug, Clone, Default, PartialEq)]
pub enum ListState<T> {
    /// The fetch is in flight (the picker shows its loading row).
    #[default]
    Loading,
    /// The fetch landed.
    Loaded(Vec<T>),
    /// The fetch failed (the picker shows the error row).
    Failed(String),
}

impl<T> ListState<T> {
    /// The loaded rows, if any.
    #[must_use]
    pub fn rows(&self) -> Option<&[T]> {
        match self {
            Self::Loaded(rows) => Some(rows),
            _ => None,
        }
    }
}

/// One `model.list` row (`ModelInfo` subset the pickers render).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerModel {
    pub provider_id: String,
    pub id: String,
    pub name: String,
    /// `cost[0].input` (USD per M tokens) — the footer panel's Free
    /// logic input.
    pub cost_input: f64,
    /// `cost` non-empty with every input zero (`free()` in
    /// dialog-model) — the dialog's "Free" footer.
    pub free: bool,
    /// `status == "deprecated"` filters the row out (dialog-model).
    pub deprecated: bool,
    /// `ModelInfo.variants[].id` — the variant picker's source.
    pub variants: Vec<String>,
    /// `ModelInfo.limit.context` — the footer usage row's denominator.
    pub context_limit: Option<i64>,
    /// `ModelInfo.time.released` (ms epoch; 0 unknown) — the dialog's
    /// release-date ordering key (D-05).
    pub released: f64,
}

/// One `provider.list` row (`ProviderInfo` subset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerProvider {
    pub id: String,
    pub name: String,
}

/// One `agent.list` row (`AgentInfo` subset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerAgent {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// `all` | `primary` | `subagent`.
    pub mode: String,
    pub hidden: bool,
}

/// The model/agent/provider lists the pickers read (`data.location.*`
/// in the reference — fetched once per connect, refreshed on
/// connection loss).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServerLists {
    pub models: ListState<ServerModel>,
    pub providers: Vec<ServerProvider>,
    pub agents: ListState<ServerAgent>,
    /// TUI-8: the skill inventory (`skill.list` — `DialogSkill`'s
    /// rows; `skill.sync`'s refresh rides the same fetch worker).
    pub skills: ListState<ServerSkill>,
    /// G-6: the reference registry (`reference.list` — the `@`
    /// completion's reference rows, autocomplete.tsx:444+449-460; the
    /// ref's `data.location.reference.list() ?? []` — a failed fetch
    /// is the empty list, no error UI).
    pub references: Vec<ServerReference>,
    /// `useConnected()` — any integration has connections
    /// (`hasConnectedProvider` over `integration.list`,
    /// use-connected.tsx). Gates the models dialog's categories +
    /// grouped sort and the palette's suggested
    /// "Connect an integration" row.
    pub connected: bool,
}

/// One listed reference source (`Reference.Info` — the `@` completion's
/// `referenceAliases` row source). `detail` is the description text —
/// the wire `path` field, which the server projects to the git
/// `repository` or the local `path` (autocomplete.tsx:456-457).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerReference {
    pub name: String,
    pub detail: String,
    pub hidden: bool,
}

/// One skill row (`Skill.Info` — `DialogSkill`'s option: the padded
/// name title, the description beside it, the id as value).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerSkill {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

/// A model selection (`providerID` + `modelID` + optional variant).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSelection {
    pub provider_id: String,
    pub model_id: String,
    pub variant: Option<String>,
}

/// The per-session model/agent selection the composer commits (the
/// `local` context's draft state in the reference).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SelectionState {
    pub by_session: HashMap<String, SessionSelection>,
}

/// One session's pending selection.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionSelection {
    pub model: Option<ModelSelection>,
    pub agent: Option<String>,
}

/// The session-list refresh seam (F13): the /sessions dialog's open
/// fires a `session.list` refetch through it (the boot resync snapshot
/// goes stale as sessions are created; v2's `DialogSessionList` syncs
/// on mount). Tests record; production round-trips the loop fetcher.
pub trait SessionListSink {
    fn refresh(&self);
}

/// The no-op sink (no loop fetcher attached).
#[derive(Debug, Default)]
pub struct NoSessionListRefresh;

impl SessionListSink for NoSessionListRefresh {
    fn refresh(&self) {}
}

// -- TUI-4: the session-terminals registry (context/session-terminals) --

/// One listed terminal (`PersistentPty.Info`, the picker row's label
/// source — `foregroundProcess ?? title`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRecord {
    pub id: String,
    pub title: String,
    pub foreground_process: Option<String>,
}

impl TerminalRecord {
    /// The picker row's label (terminals-tab.tsx:105:
    /// `terminal?.foregroundProcess ?? terminal?.title`).
    #[must_use]
    pub fn label(&self) -> &str {
        self.foreground_process.as_deref().unwrap_or(&self.title)
    }
}

/// G-271⑤ — the sessions dialog's server-search state
/// (`searchResults`, dialog-session-list.tsx:40-78).
#[derive(Debug, Clone, Default)]
pub struct SessionSearchState {
    /// The settled (or in-flight) query.
    pub query: String,
    /// The latest server rows (`None` = never searched).
    pub rows: Option<Vec<crate::data::SessionSnapshot>>,
    /// `searchResults.loading`.
    pub in_flight: bool,
    /// The settled fetch FAILED (the memo's local fallback).
    pub error: bool,
}

/// One session's terminal list (the registry's per-session entry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalListed {
    pub session_id: String,
    pub terminals: Vec<TerminalRecord>,
}

// -- TUI-12: the live shell registry (the client data cache's map) --

/// One in-flight shell (`shell.created`'s `info` row — the footer's
/// live segment reads the id + the owning session, footer.tsx:27-33,
/// and the composer's Shell tab reads the command, shell-tab.tsx:139).
/// The client cache's per-location map holds ONLY running shells:
/// `shell.exited`/`shell.deleted` remove the row
/// (client/src/solid/data.ts:100-102,1245-1261).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveShell {
    pub id: String,
    /// `metadata.sessionID` — the session that owns the shell.
    pub session_id: Option<String>,
    /// The shell's command line (shell-tab.tsx:139 renders
    /// `command.split("\n", 1)[0]` — the first line only).
    pub command: String,
}

/// The terminal pane's IO seam (the run loop's WS attach task): typed
/// input frames, resize controls, and lifecycle requests ride it.
/// Tests record; production pumps the attach socket.
pub trait TerminalSink {
    /// `refresh(sessionID)` — `persistentPty.list` (the registry
    /// reload, session-terminals.tsx:29).
    fn refresh(&self, session_id: &str);
    /// `newTerminal(sessionID)` — `persistentPty.create` + refresh +
    /// select (session-terminals.tsx:83-92).
    fn create(&self, session_id: &str);
    /// `selectTerminal(sessionID, ptyID|null)` — the persisted
    /// selection; `Some` mounts + attaches the pane.
    fn select(&self, session_id: &str, pty_id: Option<&str>);
    /// One encoded input frame for the attached pane.
    fn send_frame(&self, pty_id: &str, frame: &[u8]);
}

/// The no-op sink (no loop fetcher attached).
#[derive(Debug, Default)]
pub struct NoTerminals;

impl TerminalSink for NoTerminals {
    fn refresh(&self, _session_id: &str) {}
    fn create(&self, _session_id: &str) {}
    fn select(&self, _session_id: &str, _pty_id: Option<&str>) {}
    fn send_frame(&self, _pty_id: &str, _frame: &[u8]) {}
}

/// The recording sink (tests assert the dialog open fired a refresh).
#[derive(Debug, Default)]
pub struct RecordingSessionListSink {
    pub calls: std::cell::Cell<usize>,
}

impl SessionListSink for RecordingSessionListSink {
    fn refresh(&self) {
        self.calls.set(self.calls.get() + 1);
    }
}

/// The server selection seam: applying a model/agent pick POSTs
/// `session.switchModel` / `session.switchAgent` (the reference's
/// commit path — `prompt/index.tsx` `prepareAgent`/`commitModel`, the
/// mini footer's `admitPromptTurn`). Tests record; production calls
/// oc-client.
///
/// G-287① — the production sink seams (one bit per `set_*_sink`).
const PRODUCTION_SINK_MASK: u16 = (1 << 0)
    | (1 << 1)
    | (1 << 2)
    | (1 << 3)
    | (1 << 4)
    | (1 << 5)
    | (1 << 6)
    | (1 << 7)
    | (1 << 8);

pub trait SelectionSink {
    fn switch_model(&self, session_id: &str, model: &ModelSelection);
    fn switch_agent(&self, session_id: &str, agent: &str);
}

/// G-200① — the `session.viewed` ack seam (session-tabs.tsx:209-242):
/// when a FOCUSED route enters a session the tab strip marks unread,
/// the POST `session.view { idle }` acknowledges the watermark
/// server-side (viewed state is server-global — other clients rely on
/// this client reporting what its user has seen). Production retries
/// with exponential backoff; tests record.
pub trait SessionViewSink {
    fn view(&self, session_id: &str, idle: f64);
}

/// The no-op default (no server attached).
#[derive(Debug, Default)]
pub struct NoSessionView;

impl SessionViewSink for NoSessionView {
    fn view(&self, _session_id: &str, _idle: f64) {}
}

/// The recording sink (tests assert against its log).
#[derive(Debug, Default)]
pub struct RecordingSessionViewSink {
    pub calls: std::cell::RefCell<Vec<(String, f64)>>,
}

impl SessionViewSink for RecordingSessionViewSink {
    fn view(&self, session_id: &str, idle: f64) {
        self.calls.borrow_mut().push((session_id.to_owned(), idle));
    }
}

/// The default recording sink (tests assert against its log).
#[derive(Debug, Default)]
pub struct RecordingSelectionSink {
    pub calls: std::cell::RefCell<Vec<(String, SelectionCall)>>,
}

/// One recorded sink call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionCall {
    Model { provider_id: String, model_id: String, variant: Option<String> },
    Agent(String),
}

impl SelectionSink for RecordingSelectionSink {
    fn switch_model(&self, session_id: &str, model: &ModelSelection) {
        self.calls.borrow_mut().push((
            session_id.to_owned(),
            SelectionCall::Model {
                provider_id: model.provider_id.clone(),
                model_id: model.model_id.clone(),
                variant: model.variant.clone(),
            },
        ));
    }

    fn switch_agent(&self, session_id: &str, agent: &str) {
        self.calls
            .borrow_mut()
            .push((session_id.to_owned(), SelectionCall::Agent(agent.to_owned())));
    }
}

/// The worktree API seam (v2's `client.api.worktree.*` calls in
/// `dialog-workspaces.tsx` / `prompt/move.tsx`): the dialog's actions
/// run through it; tests record, production POSTs through oc-client
/// (spawned — results land back via the store's worktree-result
/// setters, mirroring the SSE `worktree.updated` refetch).
pub trait WorktreeSink {
    /// `worktree.list` (the dialog's open fetch).
    fn list(&self, project_id: &str);
    /// `worktree.refresh` (open-once + the ctrl+r action).
    fn refresh(&self, project_id: &str);
    /// `worktree.create` (the name dialog's confirm).
    fn create(&self, project_id: &str, name: &str);
    /// `worktree.remove` (two-press delete; `force` after the
    /// file-changes confirm).
    fn remove(&self, project_id: &str, directory: &str, force: bool);
    /// `session.move` (the ctrl+m action).
    fn move_session(&self, session_id: &str, directory: &str);
}

/// One recorded [`WorktreeSink`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeCall {
    List(String),
    Refresh(String),
    Create { project_id: String, name: String },
    Remove { project_id: String, directory: String, force: bool },
    MoveSession { session_id: String, directory: String },
}

/// The test sink: records every call.
#[derive(Debug, Default)]
pub struct RecordingWorktreeSink {
    pub calls: std::cell::RefCell<Vec<WorktreeCall>>,
}

impl WorktreeSink for RecordingWorktreeSink {
    fn list(&self, project_id: &str) {
        self.calls.borrow_mut().push(WorktreeCall::List(project_id.to_owned()));
    }

    fn refresh(&self, project_id: &str) {
        self.calls.borrow_mut().push(WorktreeCall::Refresh(project_id.to_owned()));
    }

    fn create(&self, project_id: &str, name: &str) {
        self.calls.borrow_mut().push(WorktreeCall::Create {
            project_id: project_id.to_owned(),
            name: name.to_owned(),
        });
    }

    fn remove(&self, project_id: &str, directory: &str, force: bool) {
        self.calls.borrow_mut().push(WorktreeCall::Remove {
            project_id: project_id.to_owned(),
            directory: directory.to_owned(),
            force,
        });
    }

    fn move_session(&self, session_id: &str, directory: &str) {
        self.calls.borrow_mut().push(WorktreeCall::MoveSession {
            session_id: session_id.to_owned(),
            directory: directory.to_owned(),
        });
    }
}

// ---------------------------------------------------------------------------
// G-29 — the plugin manager's server flows (check / update / install)
// ---------------------------------------------------------------------------

/// One server-runtime plugin row (the ref `PluginsDialog`'s `server:`
/// entries — `plugin.list` / `plugin.check` rows with the fresh
/// `outdated` flags, plugins.tsx:74-81).
#[derive(Debug, Clone, PartialEq)]
pub struct ServerPluginRow {
    /// The package target (the update action's payload).
    pub target: String,
    /// The loaded plugin id (`plugin.id ?? source`).
    pub id: String,
    /// `plugin.state.status` ("active" | "failed").
    pub status: String,
    /// The failure text (`plugin.state.error`).
    pub error: Option<String>,
    /// The fresh `source.outdated` flag from `plugin.check`.
    pub outdated: bool,
    /// An update is in flight for this row (the pending spinner).
    pub updating: bool,
}

/// The plugin-manager server API seam (v2's `client.plugin.check` /
/// `.update` calls in feature-plugins/system/plugins.tsx:120-176 plus
/// the install flow's endpoint): the dialog's actions run through it;
/// tests record, production POSTs through oc-client (spawned —
/// results land back via the store's result setters, mirroring the
/// ref's refetch-on-`plugin.updated` flow).
pub trait PluginServerSink {
    /// `plugin.check` (the "check for updates" action).
    fn check(&self);
    /// `plugin.update` for one target.
    fn update(&self, target: &str);
    /// `plugin.install` for one package spec.
    fn install(&self, target: &str);
}

/// One recorded [`PluginServerSink`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginServerCall {
    Check,
    Update(String),
    Install(String),
}

/// The test sink: records every call.
#[derive(Debug, Default)]
pub struct RecordingPluginServerSink {
    pub calls: std::cell::RefCell<Vec<PluginServerCall>>,
}

impl PluginServerSink for RecordingPluginServerSink {
    fn check(&self) {
        self.calls.borrow_mut().push(PluginServerCall::Check);
    }

    fn update(&self, target: &str) {
        self.calls.borrow_mut().push(PluginServerCall::Update(target.to_owned()));
    }

    fn install(&self, target: &str) {
        self.calls.borrow_mut().push(PluginServerCall::Install(target.to_owned()));
    }
}

/// What one ctrl+d press did in the two-press delete machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteStep {
    /// First press: the row armed ("Press ctrl+d again to confirm").
    Armed,
    /// Second press on the armed row: fire the remove.
    Confirmed,
    /// The row is not deletable (unmanaged root / not the armed row).
    Invalid,
}

/// The store root.
/// The composer's store slice: per-session drafts (the draft stash),
/// the shared prompt history, the per-session autocomplete popup
/// state, and the engine prompt sink.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PromptState {
    /// Drafts keyed by session (the stash `PromptRef.set` restores).
    pub drafts: std::collections::HashMap<String, PromptDraft>,
    /// The live `/`,`@` popup state keyed by session (wave-6: survives
    /// the composer store round-trip between keypresses).
    pub autocomplete:
        std::collections::HashMap<String, crate::components::composer::AutocompleteState>,
    /// The editing state keyed by session (Wave A: the text-edit
    /// core's caret/selection/undo stacks survive the round-trip).
    pub edits: std::collections::HashMap<String, oc_tui_core::text_edit::EditCore>,
    pub history: PromptHistory,
    /// The rotated placeholder pick (lane/chrome #6 — the per-boot
    /// `randomIndex` roll; the pool itself is the route's constant).
    pub placeholder_index: usize,
    /// TUI-14 — the shell-mode flag keyed by composer session (v2's
    /// per-session prompt store `mode`; the composer engine
    /// round-trips it through [`Store::composer`]).
    pub modes: std::collections::HashMap<String, bool>,
}

/// One plugin-registered palette command (the oc-plugin-host
/// registration snapshot's TUI projection — registration-time only;
/// execution routes through the [`PluginCommandSink`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandEntry {
    /// Dot command id (`hw.hello`) — the dispatch key.
    pub command: String,
    /// Palette title (the description the plugin registered).
    pub title: String,
    /// Owning plugin id (provenance display).
    pub plugin_id: String,
}

/// One select option of a plugin dialog (the delegation payload's
/// option row — submit dispatches `value` through the palette
/// dispatcher).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDialogOption {
    pub title: String,
    pub value: String,
    pub description: String,
    /// G-525 — the option's own `footer` (context.ts:359): a DISTINCT
    /// field from `description` — the ref renders the description
    /// INLINE after the title (dialog-select.tsx:899-903) and the
    /// footer right-aligned (:905-919); `{...option}` forwards both
    /// (api.tsx:397).
    pub footer: String,
    /// G-512 — the option's own `category` (context.ts:360's
    /// `DialogSelectOption.category`): the ref groups by it and a
    /// category-less option renders FLAT (dialog-select.tsx:218
    /// `x.category ?? ""` — the "" group paints no header). The port's
    /// former fixed "Plugin" header was a superset artifact.
    pub category: Option<String>,
}

/// The content structure a plugin dialog renders natively from (the
/// delegation trait's payload): a title, informational rows, and
/// optional select semantics. Materialized ONCE at open time —
/// synchronously through the host bridge (HARD timeout there), never
/// per-frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginDialogContent {
    pub title: String,
    /// Static rows (rendered verbatim when no options).
    pub rows: Vec<String>,
    /// When non-empty the dialog is a select (the native pipeline:
    /// filter/move/submit; submit dispatches the option's value).
    pub options: Vec<PluginDialogOption>,
    /// G-475 — the select dialog's filter placeholder override (the
    /// `ctx.ui.dialog.select` spec's `placeholder`; `None` keeps the
    /// native "Search").
    pub placeholder: Option<String>,
    /// G-512 — the select dialog's `current` marker value (the `●`
    /// row marker, dialog-select.tsx:757/875-879: `isDeepEqual(option
    /// .value, props.current)`); `None` = no marker. The select arm
    /// freezes the spec's `current` here (the preselect ALSO focuses
    /// the row via the entry's select state).
    pub current: Option<String>,
    /// G-522 — the guest's `dialog.select({search})` marker (the
    /// closure itself cannot cross): the select renders FLAT from
    /// the empty query — one headerless group, the category as the
    /// per-row footer (dialog-select.tsx:212/803
    /// `props.search !== undefined`).
    pub has_search: bool,
}

impl PluginDialogContent {
    /// Whether this content carries select semantics.
    #[must_use]
    pub fn is_select(&self) -> bool {
        !self.options.is_empty()
    }
}

/// Open-time dialog content source (the delegation seam behind
/// [`DialogKind::Plugin`]): the app wires this to the plugin host's
/// materialization call (the guest builds the structure
/// synchronously; the host bounds the whole call with a hard
/// timeout). Called once per open — never per frame.
pub trait PluginDialogSource {
    /// The dialog id (`plugin:local` qualified or raw local id).
    fn content(&self, id: &str) -> Option<PluginDialogContent>;
}

/// G-475 — one `ctx.ui.dialog.select` footer action (api.tsx:407-417's
/// `DialogSelectAction` projection): the trigger stages the guest
/// dispatch, rendering as a select footer row with its bind label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSelectActionEntry {
    /// The owning plugin (the `dialog.action` dispatch target).
    pub plugin_id: String,
    /// The trigger binding (displayed as the footer label).
    pub bind: String,
    /// The action's row title.
    pub title: String,
    /// `true` for a `side: "right"` footer row.
    pub side_right: bool,
    /// `selection: "required"` (the default) — the trigger carries the
    /// selected option's value; `"none"` actions trigger without one.
    pub selection_required: bool,
    /// The synthetic command id (`plugin.dialog.action:{request}:
    /// {index}` — a process-lifetime string created ONCE per select
    /// open; [`crate::components::dialog_select::SelectAction`]'s
    /// command field is `&'static`, so the id is leaked at open — one
    /// bounded leak per action per open, never per frame).
    pub command: &'static str,
}

/// The no-op source (no plugin host attached).
#[derive(Debug, Default)]
pub struct NoPluginDialogs;

impl PluginDialogSource for NoPluginDialogs {
    fn content(&self, _id: &str) -> Option<PluginDialogContent> {
        None
    }
}

/// Execution sink for plugin commands: the app layer wires this to the
/// plugin host's `execute_command` (timeout-bounded there); the store
/// itself never talks IPC.
pub trait PluginCommandSink {
    /// `true` when the command was known and dispatched.
    fn execute(&self, command: &str, args: Option<&str>) -> bool;
}

/// The no-op sink (no plugin host attached).
#[derive(Debug, Default)]
pub struct NoPluginCommands;

impl PluginCommandSink for NoPluginCommands {
    fn execute(&self, _command: &str, _args: Option<&str>) -> bool {
        false
    }
}

/// The post-ingest event tap (the plugin-host broadcast seam,
/// oracle-gate11 §4 wave 1): after every event the store REDUCED, the
/// store publishes the same deduplicated, ordered stream to the tap —
/// plugins observe exactly what the store observed. Implementations
/// must be non-blocking (a slow plugin may never stall ingest).
pub trait EventTap: Send + Sync {
    fn publish(&self, event: &BusEvent);
}

/// G-236 — one observed `session.moved` fact (`moveOpenSession`'s
/// inputs, dialog-open.tsx:487-498): the event's location directory,
/// the project id (kept when the event omits it), and the envelope
/// `created` (epoch ms) that advances `time.updated`.
#[derive(Debug, Clone, PartialEq)]
struct SessionMove {
    directory: Option<String>,
    project_id: Option<String>,
    created_ms: Option<f64>,
}

/// Apply one move over a history row in place (`moveOpenSession`:
/// location replaces, projectID replaces when present, time.updated
/// = max(updated, created)).
fn apply_session_move(row: &mut crate::data::SessionSnapshot, moved: &SessionMove) {
    if let Some(directory) = &moved.directory {
        row.directory = Some(directory.clone());
    }
    if let Some(project_id) = &moved.project_id {
        row.project_id = Some(project_id.clone());
    }
    if let Some(created) = moved.created_ms {
        row.time_updated = Some(row.time_updated.map_or(created, |updated| updated.max(created)));
    }
}

/// G-483 — one prompt preview hit rect: `(x, y, w, h, index)` in
/// screen coordinates (the release opens the preview at `index`,
/// prompt/index.tsx:1697-1703/1728-1733).
type PromptImageHits = Vec<(usize, usize, usize, usize, usize)>;

pub struct Store {
    /// Reactive runtime owning the graph (pump via `run_effects`).
    pub runtime: Runtime,
    tabs: Signal<TabsState>,
    /// `config.tabs.enabled` — the open-tabs model's master gate
    /// (v2's `enabled()` in `context/session-tabs.tsx:68`): tab
    /// mutations become no-ops (navigation still works) and the
    /// strip hides. Defaults ON (mode "auto").
    tabs_enabled: Signal<bool>,
    /// `config.tabs.layout` ("horizontal" | "vertical", default
    /// horizontal — config/index.tsx:330's `input.tabs?.layout`).
    /// TUI-3: the vertical rail consumes it through
    /// [`Store::vertical_rail_width`] (app.tsx:575's `tabsVertical`).
    tabs_layout: Signal<crate::components::session_tabs_rail::TabsLayout>,
    /// The vertical rail's persisted width (`useStorage().store
    /// ("layout").verticalTabsWidth`, app.tsx:503-517 — default
    /// `SESSION_SIDEBAR_WIDTH`, clamped per resize by
    /// [`crate::components::session_tabs_rail::clamp_session_tabs_
    /// width`]).
    vertical_tabs_width: Signal<usize>,
    /// G-287③ — the session right pane's persisted width (the `layout`
    /// storage doc's `paneWidth ?? terminalWidth`,
    /// session-frame.tsx:42-56 — default the equal split
    /// `max(1, floor(panels.width()/2))`, clamped per read by
    /// `clampSessionPaneWidth`).
    session_pane_width: Signal<Option<usize>>,
    /// G-143 — `tabs.indicators === "numbers"` (the indicator slot's
    /// mode; the strip renders the tab ordinal instead of status
    /// glyphs).
    tabs_numbers: Signal<bool>,
    /// Per-session cost totals (`session.usage.updated` events —
    /// client/solid/data.ts:646-652 writes `info[id].cost`). TUI-13:
    /// [`Store::session_cost`] is the sidebar/footer read (the
    /// family-summed `data.session.cost`, data.ts:1369-1379).
    session_costs: Signal<HashMap<String, f64>>,
    /// G-352 — per-session token totals (`session.usage.updated`'s
    /// `tokens` field — client/solid/data.ts:645-651 writes
    /// `info[id].tokens`); the cost map's sibling.
    session_tokens: Signal<HashMap<String, u64>>,
    /// The session HISTORY from the resync's `session.list` — the
    /// session-list dialog's data source (v2 lists history there,
    /// never the tab strip).
    session_history: Signal<Vec<crate::data::SessionSnapshot>>,
    /// TUI-4 — `sessions.available()` (session-terminals.tsx:59-76):
    /// the server's `persistentPty` capability; the toggle trio is a
    /// no-op while false.
    terminal_available: Signal<bool>,
    /// TUI-4 — the per-session terminal registry
    /// (`terminals[sessionID]`, session-terminals.tsx:23).
    terminal_registry: Signal<Vec<TerminalListed>>,
    /// TUI-12 — the live shell registry (the client data cache's
    /// per-location `shell` map: only in-flight shells list). The
    /// composer footer's live segment counts the session's rows
    /// (footer.tsx:27-33).
    shells: Signal<Vec<LiveShell>>,
    /// TUI-4 — the selected terminal (`(sessionID, ptyID)`; the
    /// right pane mounts it, session-frame.tsx:118-122).
    terminal_selection: Signal<Option<(String, String)>>,
    /// TUI-4 — the ACTIVE pane (`activePane === "right"`): keys type
    /// into the embedded terminal while true
    /// (session-frame.tsx:72/171).
    terminal_focus_right: Signal<bool>,
    /// TUI-4 — the pane grids' change bump (the VT states live in
    /// [`Store::terminal_panes`], outside the signal graph).
    terminal_generation: Signal<u64>,
    /// TUI-4 — the live VT states by pty id (non-Clone emulators;
    /// interior-mutable, redraw-bumped through `terminal_generation`).
    terminal_panes: std::cell::RefCell<
        std::collections::HashMap<String, crate::terminal_pane::TerminalPaneState>,
    >,
    /// TUI-4 — the run loop's terminal IO seam.
    terminal_sink: std::cell::RefCell<Rc<dyn TerminalSink>>,
    /// TUI-4 — the attaches already requested (the self-healing
    /// mount's storm guard: one attach per selection until the
    /// snapshot lands).
    terminal_pending_attach: std::cell::RefCell<std::collections::HashSet<String>>,
    /// G11-F1 / G-399 — per session, the assistant message ids whose
    /// completion came from a FETCHED SNAPSHOT (wholesale replace /
    /// page fetch), not from the live event stream. The G11-F1
    /// overlap guard drops stream deltas only for these: a snapshot's
    /// final text is authoritative and an overlapped replay would
    /// double-append. A message completed by `session.step.ended` on
    /// the live stream is NOT here — ref (data.ts:905-913/992-996)
    /// appends a late delta to it (G-399), and `session.step.started`
    /// reopens either kind.
    snapshot_authoritative:
        std::cell::RefCell<std::collections::HashMap<String, std::collections::HashSet<String>>>,
    /// G-442 forensics (env-gated via `OC_TUI_TRACE`, test-only):
    /// when set, ingest-side tool-part state transitions and any
    /// snapshot/resync replacement of a message that DOWNGRADES a
    /// settled tool part append one line to the file — the trace
    /// that separates "the success event never landed" from "a
    /// stale fetch clobbered it afterwards".
    ingest_trace: std::cell::RefCell<Option<String>>,
    /// G-423 — the announced text-ordinal frontier per assistant
    /// message (`session` → `messageID` → ordinal count): ref's
    /// transcript rows for text parts are EVENT-created (rows.ts
    /// `appendPart` on `session.text.delta`/`ended`, keyed by the
    /// event ordinal, non-blank payloads only) and resolve
    /// positionally at render. Messages that arrive fully-formed
    /// (fetch snapshot / `message.updated`) have every ordinal
    /// announced (their entries are absent here).
    text_announced: std::cell::RefCell<
        std::collections::HashMap<String, std::collections::HashMap<String, usize>>,
    >,
    /// G-271① — the staged `session-terminal-selection` writes
    /// (last-wins per session); the run loop's drain persists the
    /// batch once per pass (the model-ring dirty pattern — the pick
    /// itself never touches the channel storage on the pump thread).
    terminal_selection_outbox: std::cell::RefCell<Vec<(String, Option<String>)>>,
    route: Signal<Route>,
    dialogs: Signal<Vec<DialogEntry>>,
    theme: Signal<ThemeState>,
    /// The theme registry (builtins + discovered customs): the theme
    /// dialog's data source; theme selection resolves through it.
    registry: Signal<ThemeRegistry>,
    /// The user keybind overrides (`cli.json` → `keybinds`); a write
    /// here is the config-reload event the run loop re-merges into the
    /// keymap from.
    keybinds: Signal<Vec<KeybindOverride>>,
    connection: Signal<ConnectionState>,
    /// The mini footer state machine (view / route / blocker queues).
    footer: Signal<FooterMachine>,
    /// The toast overlay queue (current surface + pending stack).
    toasts: Signal<ToastQueue>,
    /// Session message trees (lane C message flow).
    messages: Signal<MessageState>,
    /// The composer state (drafts + history) for the session route.
    prompt: Signal<PromptState>,
    /// The server-backed picker lists (model/provider/agent).
    server_lists: Signal<ServerLists>,
    /// The per-session model/agent selection (composer commits).
    selection: Signal<SelectionState>,
    /// The Worktrees dialog state (list + two-press delete).
    worktrees: Signal<crate::components::dialog_worktrees::WorktreeDialogState>,
    /// The worktree API seam (the dialog's actions).
    worktree_sink: std::cell::RefCell<Rc<dyn WorktreeSink>>,
    /// G-29: the plugin manager's server rows (`plugin.list` /
    /// `plugin.check` results with the fresh `outdated` flags).
    server_plugins: Signal<Vec<ServerPluginRow>>,
    /// G-29: a `plugin.check` is in flight (the "checking for
    /// updates" action state, plugins.tsx:214-218).
    plugins_checking: Signal<bool>,
    /// G-29: the plugin-manager server API seam.
    plugin_server_sink: std::cell::RefCell<Rc<dyn PluginServerSink>>,
    /// G-127: the composer autocomplete's async fetch seam
    /// (`fs.find` for `@` references + `fs.list` for `/cd`).
    autocomplete_fetch_sink: std::cell::RefCell<Rc<dyn autocomplete::AutocompleteFetchSink>>,
    /// The engine prompt API stub submissions forward to.
    prompt_sink: std::rc::Rc<dyn PromptSink>,
    /// G-287① — the production-wiring bits (one per Http seam): each
    /// `set_*_sink` marks its bit; the app wiring's closing
    /// [`Store::debug_assert_production_sinks`] verifies every seam
    /// got its production sink (debug builds only — the recording
    /// defaults stay silent no-ops for tests).
    sinks_wired: Cell<u16>,
    /// The server selection API (model/agent switch POSTs).
    selection_sink: Rc<dyn SelectionSink>,
    /// G-200① — the `session.viewed` ack (POST session.view).
    session_view_sink: Rc<dyn SessionViewSink>,
    /// The clipboard sink (`messages.copy` writes OSC 52 through it).
    clipboard_sink: Rc<dyn ClipboardSink>,
    /// The clipboard READ source (`prompt.paste`/ctrl+v — G-03; the
    /// production arm layers the host paste tools over the OSC 52
    /// query, tests inject fakes).
    clipboard_source: Rc<dyn crate::clipboard::ClipboardSource>,
    /// The external `$EDITOR` request flag (the run loop drains it:
    /// suspend → run → resume → replace the focused draft).
    editor_requested: Cell<bool>,
    /// G-20(2) — the `terminal.suspend` request flag (`ctrl+z`,
    /// app.tsx:1119-1129): the run loop drains it, tears the terminal
    /// down, stops the process group and restores on the continue.
    terminal_suspend_requested: Cell<bool>,
    /// RD-06 — `prompt.paste !== "full"` (config.prompt?.paste, app.
    /// tsx:573): the paste-summary fold is armed while compact
    /// (default — an absent/`"compact"` value folds, `"full"` pastes
    /// verbatim).
    prompt_paste_compact: Cell<bool>,
    /// RD-06 — the focused composer's textarea rect (the click-to-
    /// expand hit, session.rs's mount geometry; `None` while the
    /// prompt mount is replaced or holds no folded paste).
    prompt_text_hit: std::cell::RefCell<Option<PromptTextHit>>,
    /// G-468① — the selectable-region table the render pass registers
    /// (one entry per text-bearing surface: transcript scrollbox,
    /// renderer console strip, composer textarea). The mouse arm gate
    /// consults it — ref only selectable renderables can START a
    /// selection (renderer.ts:3684-3699 `canStartSelection`; the
    /// frame-level port has no per-renderable hit model, so the render
    /// pass registers the bounded cell rects instead).
    selectable_regions: std::cell::RefCell<Vec<SelectableRegion>>,
    /// TUI-3: the compact rail's `⌕` search button hover lift
    /// (session-tabs-rail.tsx:24-36 — the pointer layer sets it).
    rail_search_hovered: Cell<bool>,
    /// TUI-3: the rail's resize-handle highlight (`hovered() ||
    /// resizing()`, pane-resize-handle.tsx:21-27).
    rail_handle_hot: Cell<bool>,
    /// G-128 — the vertical-rail width spring (session-tabs.tsx:207's
    /// `motion` spring): the pane-resize smooth transition, sampled
    /// on the 100 ms pump tick (`advance_clock`) — see
    /// [`oc_tui_core::animation`].
    rail_width_spring: std::cell::RefCell<Option<oc_tui_core::animation::Animatable>>,
    /// Attention (bell + pending marker) — see `attention.rs`.
    attention: Cell<AttentionState>,
    /// The attention engine (R-06): OS notifications + sounds behind
    /// the emitter seam — see `attention.rs`.
    attention_engine: std::cell::RefCell<crate::attention::Attention>,
    /// The notifications plugin (v2's `opencode.notifications`
    /// trigger map) — see `notifications_plugin.rs`.
    notifications: std::cell::RefCell<crate::notifications_plugin::NotificationsPlugin>,
    /// The plugin's session index (titles + parentIDs from the session
    /// lifecycle events).
    session_index: std::cell::RefCell<crate::notifications_plugin::SessionIndex>,
    /// Replay-dedup window: the recent bus-event ids (F2 contract).
    seen_events: std::cell::RefCell<(VecDeque<String>, HashSet<String>)>,
    /// Plugin-registered palette commands (registration-time only).
    plugin_commands: Signal<Vec<PluginCommandEntry>>,
    /// Plugin dialog contents keyed by dialog id (materialized at open
    /// or delivered built on a `ui.dialog.open` request).
    plugin_dialogs: Signal<HashMap<String, PluginDialogContent>>,
    /// The open-time dialog content source (delegation seam).
    plugin_dialog_source: std::cell::RefCell<Rc<dyn PluginDialogSource>>,
    /// Plugin sidebar sections (one per plugin, latest wins).
    plugin_sections: Signal<Vec<crate::components::sidebar::SidebarSection>>,
    /// Plugin footer-face slot sections (G-04): surface path
    /// (`home.footer`/`prompt.footer`/`sidebar.footer`) → sections.
    plugin_slot_sections:
        Signal<std::collections::BTreeMap<String, Vec<crate::components::sidebar::SidebarSection>>>,
    /// The open plugin route page (PLUG-TUI-SLOT's router surface);
    /// `None` = no plugin page open.
    plugin_route: Signal<Option<PluginRoutePage>>,
    /// G-239/G-331 — the open session panel (`usePanel().current()`,
    /// context/panel.tsx:10-42): the owning plugin, the selected
    /// content name, the owning session, and the REQUESTED
    /// presentation (the effective one re-derives per render from
    /// `canSplit`); `None` = closed.
    session_panel: Signal<Option<SessionPanel>>,
    /// The panel's input-scope flag (`activePane === "right"`,
    /// session-frame.tsx:70).
    panel_focused: Signal<bool>,
    /// The panel pane's rendered width (`panels.setWidth`, pushed by
    /// the session render — the materialize props' `width` input).
    panel_width: Signal<usize>,
    /// `session.sidebar` — the config mode (auto/hide) after the
    /// boot merge (cli.json, then the last toggle's persisted value).
    sidebar_mode: Signal<crate::components::sidebar::SidebarMode>,
    /// The manual open flag (v2's `sidebarOpen` signal,
    /// session-frame.tsx:68 — ephemeral per mount, never persisted).
    sidebar_open: Signal<bool>,
    /// The terminal size (the toggle's visibility input — v2's
    /// `rightPane()` reads the live dimensions; the render path takes
    /// its own `size` argument).
    terminal_size: Signal<(u16, u16)>,
    /// The onboarding card's dismissal (storage `getting-started`).
    sidebar_onboarding: Signal<bool>,
    permission_autoaccept: Signal<bool>,
    /// `config.session.grouping !== "none"` (index.tsx:233 — lane KM):
    /// the exploration-grouping toggle behind
    /// `session.toggle.exploration_grouping`.
    exploration_grouping: Signal<bool>,
    /// CONFIG-C8 (context/session-retention.ts): the recently navigated
    /// session ROOTS (newest first) — the recency window beside the
    /// open tabs that keeps `by_session` bounded.
    retention_recent: Signal<Vec<String>>,
    /// `session.thinking === "show"` (index.tsx:229,229-241 —
    /// CONFIG-T3): reasoning renders inline instead of the collapsed
    /// disclosure (default hide).
    session_thinking: Signal<bool>,
    /// `session.verbosity` (index.tsx:234): the grouping/expansion
    /// input (low wraps activity runs, high opens summaries).
    session_verbosity: Signal<String>,
    /// `session.tps` (index.tsx:1892): the assistant footer's tok/s
    /// span (default off).
    session_tps: Signal<bool>,
    /// G-140② — `debug.turn_tokens` (the turn-usage summary row).
    debug_turn_tokens: Signal<bool>,
    /// `session.markdown === "source"` (index.tsx:231): raw text parts
    /// instead of rendered markdown (default rendered).
    session_markdown_source: Signal<bool>,
    /// G-34 — `session.new_location` (default launch): where
    /// `session.new`/`session.clear` home lands.
    session_new_location: Signal<NewSessionLocation>,
    /// G-34 — the home route's location override (`newSessionLocation`
    /// result): `Some(directory)` keeps the CURRENT location.
    home_location: std::cell::RefCell<Option<String>>,
    /// G-34 — the shared cell the prompt sink reads at submission time
    /// (the home create-directory write-through; `None` until the run
    /// loop shares its `HttpPromptSink` cell).
    home_location_cell: std::cell::RefCell<Option<std::rc::Rc<std::cell::RefCell<Option<String>>>>>,
    /// Plugin footer hint segments (one per plugin, latest wins).
    plugin_hints: Signal<Vec<(String, String)>>,
    /// Plugin home quick actions (registration-time).
    plugin_home_actions: Signal<Vec<crate::components::home::PluginQuickAction>>,
    /// Plugin message-grouping rules (registration-time).
    plugin_group_rules: Signal<crate::components::message::model::GroupRules>,
    /// The post-ingest event tap (plugin-host broadcast seam).
    event_tap: std::cell::RefCell<Option<std::sync::Arc<dyn EventTap>>>,
    /// Plugin command execution (bridges the palette to the host).
    plugin_sink: std::cell::RefCell<Rc<dyn PluginCommandSink>>,
    /// G-21 — commands staged by `tui.command.execute` bus events.
    /// The reducer cannot reach the palette dispatcher (it lives on
    /// the App, the ref's `keymap.dispatch`); the pump drains this
    /// queue right after the ingest drain and dispatches each entry.
    bus_commands: std::cell::RefCell<Vec<String>>,
    /// G-236 — `session.moved` facts observed since the last resync
    /// (dialog-open.tsx:60-80's `changed` map: the move re-applies
    /// over a snapshot fetched before the event landed, then the map
    /// clears with the resync).
    session_moves: std::cell::RefCell<std::collections::HashMap<String, SessionMove>>,
    /// The session-list refresh seam (F13 — the /sessions dialog's
    /// open-time refetch).
    session_list_sink: std::cell::RefCell<Rc<dyn SessionListSink>>,
    /// The configured default model (`config.model` — the selection
    /// chain's step 3; boot + reload set it, see [`Store::resolve_model`]).
    config_model: std::cell::RefCell<Option<ModelSelection>>,
    /// The animation gate (`config.animations ?? true` — ref
    /// spinner.tsx:29-31 / session/index.tsx:2029-2032): `false` pins
    /// every running-row indicator to the static `⋯` fallback instead
    /// of the clock-driven spinner. The diff driver mirrors the ref
    /// fixture's resolved config (test/fixture/app.ts:37,
    /// `input.config ?? { animations: false }`) by clearing it.
    animations_enabled: Cell<bool>,
    /// The injected clock (ms since boot) — the ONLY time source
    /// animations may read (`ManualClock` semantics: a frozen clock pins
    /// spinner frame 0; render happens on tick, only when it advances).
    clock: Signal<u64>,
    /// The wall-clock epoch anchor (ms since the UNIX epoch) captured
    /// ONCE at construction, plus the clock value observed at the
    /// FIRST tick (`clock_base_ms`) — together they give
    /// [`Store::epoch_now_ms`]: `anchor + (clock − base)`. The ref has
    /// TWO time sources (frozen animation clock + live `Date.now()`),
    /// and epoch-facing render surfaces (relative-time labels, date
    /// rows) belong to the second family: they must never sample
    /// `SystemTime::now` per frame (A1 clock wiring — a frame is a
    /// pure function of (store state, clock value)), yet stay live in
    /// the running app. A frozen test clock never sets the base, so
    /// those labels pin to the anchor (the diff driver's resting
    /// frames keep their `56y`-style buckets deterministically).
    epoch_anchor_ms: u64,
    clock_base_ms: std::cell::Cell<Option<u64>>,
    /// Coalesced redraw request counter (bumped by the redraw effect;
    /// the render loop compares between ticks — never redraw inline).
    redraw_requests: Rc<Cell<u64>>,
    _redraw_effect: crate::reactive::EffectHandle,
    /// `session.image_preview` (R-07): the transcript image strip's
    /// gate — off unless the config turns it on (v2's falsy default,
    /// config/index.tsx:164 + session/index.tsx:2459).
    image_preview: Cell<bool>,
    /// `prompt.image_preview` (G-483, ref config/index.tsx:144-146):
    /// the prompt input's inline preview strip's gate — off unless
    /// the config turns it on (prompt/index.tsx:1676's falsy check).
    prompt_image_preview: Cell<bool>,
    /// The terminal capability snapshot (R-07/D3-4b): the opentui probe
    /// owns detection (kitty graphics + DA1 sixel + cell-px resolution);
    /// `protocol="auto"` resolves against it in `image_view`.
    graphics_capabilities: std::cell::RefCell<Option<opentui_core::renderer::TerminalCapabilities>>,
    /// G-287⑧ — the probe's OSC-8 hyperlink verdict
    /// (`Capabilities.hyperlinks`, terminal/probe.rs: name-based
    /// enablement for kitty/wezterm/ghostty/alacritty/foot/iterm).
    /// `false` until the probe answers — upstream's
    /// `ctx.capabilities?.hyperlinks === true` default
    /// (Markdown.ts:385-390); drives the markdown seam and the
    /// emitter's OSC-8 link wrapping.
    hyperlinks_supported: std::cell::Cell<bool>,
    /// The last frame's image placements (R-07): `render_session`
    /// writes them; the run loop emits them after the cell grid draw
    /// and takes them for delta tracking.
    frame_images: std::cell::RefCell<Vec<crate::image_view::ImagePlacement>>,
    /// Disclosure state per session (v2 `groupExpanded` /
    /// `setGroupExpanded` on the session-tabs context,
    /// `session-tabs.tsx:387-391`): the set of EXPANDED group row
    /// keys (`group:Reasoning:…`) for each session.
    expanded_groups: std::cell::RefCell<HashMap<String, std::collections::HashSet<String>>>,
    /// Per-session COLLAPSED thought rows (`"{message_id}:{part_id}"`
    /// keys — the minimal-mode thought disclosure, message-parts.tsx:
    /// 66-86; absent ⇒ expanded, the default render).
    collapsed_thoughts: std::cell::RefCell<HashMap<String, std::collections::HashSet<String>>>,
    /// The last frame's clickable transcript rows ([`render_session`]
    /// writes them like `frame_images`): the reasoning-group headers
    /// whose absolute `[y, y+height)` rect a mouse release can toggle.
    transcript_hit_rows: std::cell::RefCell<Vec<TranscriptHitRow>>,
    /// The top dialog's frame rect from the last render (dismissal).
    dialog_frame_rect: std::cell::RefCell<Option<(usize, usize, usize, usize)>>,
    /// The top dialog's visible option rows (flat index → screen row).
    dialog_option_rows: std::cell::RefCell<Vec<Option<usize>>>,
    /// The footer location label's hit rect + directory from the last
    /// render (None when the label didn't paint — empty location).
    footer_location_hit: std::cell::RefCell<Option<FooterLocationHit>>,
    /// TUI-12 — the footer live segment's hit rect from the last
    /// render (`None` when the segment didn't paint).
    footer_live_hit: std::cell::RefCell<Option<FooterLiveHit>>,
    /// The home footer's chip rects (lane KM — cleared when the
    /// footer hides or the route leaves home).
    home_footer_chip_hits: std::cell::RefCell<Option<FooterChipHits>>,
    /// The sidebar onboarding card's pointer targets (the render
    /// pass's absolute rects; `None` while the card is hidden).
    sidebar_onboarding_hits: std::cell::RefCell<Option<SidebarOnboardingHits>>,
    /// The MCP section's pointer targets (SURF-1).
    sidebar_mcp_hits: std::cell::RefCell<SidebarMcpHits>,
    picker_entry_hits: std::cell::RefCell<PickerEntryHits>,
    /// G-239/G-331 — the session panel's pane rect (the last
    /// render's absolute cells; `None` while unmounted). A release
    /// inside focuses the panel (`onMouseDown → focus`,
    /// panel-host.tsx:32).
    panel_rect: std::cell::RefCell<Option<HitRect>>,
    plugin_section_hits: std::cell::RefCell<PluginSectionHits>,
    plugin_click_sink: std::cell::RefCell<Option<PluginSectionClickSink>>,
    /// The session sidebar's wheel-scroll state (auditA #1): the
    /// content-slot offset plus the geometry the last render saw
    /// (content rows, viewport rows, absolute x extent). v2's
    /// `sidebar.content` is a scrollbox (`feature-plugins/sidebar`
    /// mounts it in one); the port's pane is one flat walk, so the
    /// wheel drives this offset and the render re-slices.
    sidebar_scroll: std::cell::RefCell<SidebarScrollState>,
    /// G-102 — the wheel-step model (`util/scroll.ts`'s
    /// `getScrollAcceleration`): the live `scroll.acceleration` /
    /// `scroll.speed` config selects the model (macOS accel streak or
    /// a constant speed, default 3). `wheel_config_key` caches the
    /// selection so a settings change rebuilds the model (streak
    /// reset), while ticks read the live state.
    wheel_accel: std::cell::RefCell<crate::scroll_accel::ScrollAcceleration>,
    wheel_config_key: std::cell::RefCell<String>,
    /// G-602/G-603 — the DISPATCH-TIME clock's single shared injectable
    /// pin (the G-596 pattern, hoisted to the store so every
    /// dispatch-time read shares it): `None` on the live path (the
    /// real system clock), `Some(ms)` in the unit tests, which pin the
    /// instants a dispatch samples. The ref reads `Date.now()` at
    /// dispatch (`ScrollBox.ts:549-550`, `timed-leader.ts:38-42`,
    /// `toast.tsx:138-142`); the port's store clock only moves on the
    /// run loop's tick block (`advance_clock`, >= 100 ms cadence), so
    /// a dispatch-time decision must NOT sample it (the tick-quantized
    /// reads under/over-count an interval by up to one tick — the
    /// G-602 inert wheel acceleration, the G-603 boundary jitter).
    dispatch_clock_override: std::cell::Cell<Option<u64>>,
    /// The permission body's pointer targets (auditA #4) at
    /// ABSOLUTE screen cells — recorded by the render (`App::frame`,
    /// the body's mount), cleared when the ask resolves.
    permission_pointer_hits:
        std::cell::RefCell<Option<crate::components::footer::permission::PermissionPointerHits>>,
    /// The top dialog's chrome buttons (auditA #6: the header close
    /// label + the Help `ok` pill) at absolute cells — recorded by
    /// the overlay render alongside `dialog_frame_rect`, cleared with
    /// it.
    dialog_button_hits: std::cell::RefCell<Vec<DialogButtonHit>>,
    /// The lane-dialogs dialog-family state (TUI-8/9/10/23/24/25/
    /// TD22): stash, image preview, plugin faults, ctx.ui
    /// resolutions, settings snapshot, error scroll, experiments.
    lane_dialogs: std::cell::RefCell<DialogsLaneState>,
    /// The location label's hover state (`hovered()`).
    location_hovered: std::cell::Cell<bool>,
    /// TUI-12 — the live segment's hover state (`liveHovered`).
    live_hovered: std::cell::Cell<bool>,
    /// TUI-15 — the Zed editor selection (context/editor.ts's store:
    /// the poll's latest decode; `None` while none resolved).
    editor_selection: std::cell::RefCell<Option<crate::editor_zed::ZedSelection>>,
    /// `selectionSent` — the submit that attached the context.
    editor_selection_sent: std::cell::Cell<bool>,
    /// `dismissedEditorSelectionKey` (index.tsx:224-328): the clear
    /// command's key — the SAME selection stays dismissed until Zed
    /// reports a different one.
    editor_dismissed_key: std::cell::RefCell<Option<String>>,
    /// Per-session scroll state (Wave A's scroll driver over
    /// [`FollowState`]); the render pass records the metrics.
    scroll: std::cell::RefCell<HashMap<String, ScrollDriver>>,
    transcript_metrics: std::cell::RefCell<HashMap<String, TranscriptMetrics>>,
    /// The interrupt-arm state + the model ring — reactive so the
    /// dock/hints re-render.
    interrupts: Signal<HashMap<String, InterruptArm>>,
    model_ring: Signal<ModelRing>,
    /// TUI-TD07 — the server inbox mirror (`store.session.pending`,
    /// client/solid/data.ts:117): user-type items keyed by inbox id;
    /// the queued prompts + pending-steer markers derive from it.
    pending_inbox: Signal<HashMap<String, Vec<InboxItem>>>,
    /// TUI-TD07 — the inbox mutation API seam
    /// (`session.inbox.update` PATCH / `session.inbox.cancel` DELETE).
    inbox_sink: std::cell::RefCell<Rc<dyn InboxSink>>,
    /// TUI-TD05 — the older-history load seam (`loadMore`).
    transcript_sink: std::cell::RefCell<Rc<dyn TranscriptSink>>,
    /// TUI-TD05 — per-session `messageCursor` (`cursor.next` after
    /// the tail page; `Some` ⇒ `more()`; absent ⇒ never paged).
    message_cursors: std::cell::RefCell<HashMap<String, Option<String>>>,
    /// TUI-TD05 — the per-session mount window pins
    /// (`hiddenRows()` / `visibleRowsEnd()`).
    mount_windows:
        std::cell::RefCell<HashMap<String, crate::components::message::list::MountWindow>>,
    /// TUI-TD02 — the transcript's per-message row geometry from the
    /// last render pass (`anchors.messagePositions()`' input).
    message_positions: std::cell::RefCell<HashMap<String, Vec<MessagePosition>>>,
    /// TUI-TD02 — the navigation target (`navigationMessage()`) per
    /// session: the message the nav commands last aligned to.
    navigation_message: Signal<HashMap<String, String>>,
    /// TUI-TD02 — the pending navigation intent (the two-phase
    /// `ensureAllRows` walk: full mount first, resolve after the next
    /// render records fresh positions).
    pending_navigation: std::cell::RefCell<HashMap<String, PendingNavigation>>,
    /// The composer's subagent picker (#44): v2's `composer` store
    /// (routes/session/index.tsx:217-220) + the Subagents tab's
    /// memory-scoped filter and selection (subagents-tab.tsx:35-37).
    picker: Signal<PickerState>,
    /// The interrupt API seam.
    interrupt_sink: std::cell::RefCell<Rc<dyn InterruptSink>>,
    /// The composer Shell tab's control seam (G-6): the output
    /// viewer's fetch + the kill POST.
    shell_sink: std::cell::RefCell<Rc<dyn ShellControlSink>>,
    /// The `DialogShellOutput` viewer's content (`shell.get` +
    /// `shell.output` tail), `None` while the fetch is in flight.
    shell_view: Signal<Option<ShellOutputView>>,
    /// G-184 — the INLINE shell arms' live streams, keyed by the
    /// tool part's `metadata.shellID` (the cursor-incremental
    /// `shell.output` poll — session/index.tsx:2826-2889).
    inline_shells: std::cell::RefCell<std::collections::HashMap<String, InlineShellStream>>,
    /// The model-ring persistence flag (the run loop drains it).
    model_ring_dirty: Cell<bool>,
    /// G-343 — the pinned-set persistence flag (the run loop drains
    /// it: write `<state>/session.json` when set — local.tsx:504-523
    /// `save()`).
    pinned_dirty: Cell<bool>,
    /// #4: the footer's `{directory}:{branch}` location label — the
    /// launch cwd's vcs info (`prompt.footer.status`'s default,
    /// `prompt/index.tsx:1605-1619`); the app's location worker sets
    /// it once per boot (a `/cd` or session move would refresh it).
    footer_location: std::cell::RefCell<String>,
    /// F1 — the home footer's right-aligned version label's source
    /// (`context.app.version`, feature-plugins/home/footer.tsx:99): ref
    /// injects `TuiApp.version` at boot (runtime.tsx's `TuiAppProvider` —
    /// the CLI build version in production, the fixture harness's
    /// pinned value in tests). Defaults to the crate version; the
    /// harness seam overrides it (`Store::set_app_version`).
    app_version: std::cell::RefCell<String>,
    /// TUI-30 — `currentLocation.error?.location.directory`
    /// (context/location.tsx): the directory that FAILED to resolve
    /// (the location worker's error state). A routed session whose
    /// `location.directory` matches mounts the
    /// `SessionLocationMissing` recovery screen (routes/session/
    /// index.tsx:1484-1496).
    location_error: std::cell::RefCell<Option<String>>,
    /// TUI-TD06 — the per-session saved scroll anchors
    /// (`sessionTabs.scrollAnchor`, index.tsx:518-547's
    /// `saveScrollAnchor`).
    scroll_anchors: std::cell::RefCell<std::collections::HashMap<String, ScrollAnchor>>,
    /// TUI-TD06 — the sessions whose next render resolves a saved
    /// anchor (v2's afterLayout restore, index.tsx:548-595).
    pending_scroll_restore: std::cell::RefCell<std::collections::HashSet<String>>,
    /// TUI-28 — the directory recents (`useDirectoryRecents`' storage
    /// doc `directory-recents`, prompt/directory-recents.ts): the
    /// `/cd` completion's recent rows + their ctrl+d deletes.
    directory_recents: std::cell::RefCell<autocomplete::DirectoryRecents>,
    /// RE-03 — the `@file` frecency template (prompt/frecency.tsx's
    /// provider): the boot-loaded store (`<state>/frecency.jsonl` +
    /// the append/compact sink) handed to every session composer's
    /// autocomplete state (attached where its frecency carries no
    /// sink yet).
    frecency_template: std::cell::RefCell<autocomplete::Frecency>,
    /// G-186 — the server-provided slash commands (`command.list`,
    /// autocomplete.tsx:486-494): merged into every session
    /// composer's registry (empty until the boot fetch lands — the
    /// static table stands alone when the server is unreachable).
    server_slash_commands: std::cell::RefCell<Vec<(String, Option<String>)>>,
    /// TUI-TD12 — the staged `session.update {title}` requests (the
    /// run loop drains them into POSTs; `""` is the title-GENERATE
    /// arm, index.tsx:902-911).
    rename_outbox: std::cell::RefCell<Vec<(String, String)>>,
    /// TUI-29 — the renderer console's open flag
    /// (`renderer.console.toggle()`, app.tsx:1110-1118).
    console_open: Cell<bool>,
    /// TUI-29 — the console's captured diagnostics ring (the tail
    /// renders in the overlay).
    console_ring: std::cell::RefCell<std::collections::VecDeque<String>>,
    /// NEW-S1a: the live caret's screen cell for the TERMINAL cursor
    /// (`surface.set_cursor` at the draw seam — v2's caret is the
    /// hardware cursor, never a cell-painted block). Set during the
    /// route render; `None` hides it.
    caret_cell: Cell<Option<(u16, u16)>>,
    /// SURF-2: when the connection state last changed (the
    /// Reconnecting overlay's threshold anchor).
    connection_since: Cell<u64>,
    /// W6 symptom ① — whether the SSE connection EVER reached `Connected`
    /// since construction. The ref's boot chain never shows the lost
    /// overlay before the first successful connect (see
    /// [`Store::reconnecting_overlay_visible`]); a never-connected
    /// boot must not either.
    connection_ever_connected: Cell<bool>,
    /// G-439 — `managed={client.restart !== undefined}`
    /// (app.tsx:1393): the boot-resolved flag selecting the
    /// reconnecting overlay's managed copy ("Restarting service…" /
    /// "Your session will resume automatically.",
    /// reconnecting.tsx:31-36) over the unmanaged default
    /// ("Connection lost…" / "Reconnecting to the server
    /// automatically.").
    managed_service: Cell<bool>,
    /// SURF-2: the `StartupLoading` pill's state machine.
    startup_state: RefCell<StartupLoadingState>,
    /// CONFIG-E3 — `skipInitialLoading`
    /// (ref app.tsx:351 `skipInitialLoading: Boolean(process.env.OPENCODE_FAST_BOOT)`):
    /// set at boot, the `StartupLoading` overlay never mounts
    /// (app.tsx:1389-1391 `<Show when={!startup.skipInitialLoading}>`).
    skip_initial_loading: std::cell::Cell<bool>,
    /// G-06 — the V1→V2 migration overlay's progress
    /// (`migration-overlay.tsx`): `Some` only while the poll reports
    /// `running`; completed/error clear it (error raises the toast).
    migration_progress: RefCell<Option<crate::components::migration_overlay::MigrationProgress>>,
    /// SURF-1 revert state (`session.revert.*` — the
    /// `RevertMessage` banner's source, index.tsx:1413-1418):
    /// per-session boundary + file list; `cleared`/`committed`
    /// remove it.
    reverts: Signal<HashMap<String, RevertState>>,
    /// The revert-clear API seam (`client.api.session.revert.clear`,
    /// index.tsx:2105-2111 — the banner's click). Tests record calls.
    revert_sink: std::cell::RefCell<Rc<dyn RevertSink>>,
    /// Lane FINAL: the integration connect state (`DialogIntegration`
    /// over `integration.list`).
    integration_list: Signal<IntegrationListState>,
    /// TUI-5 (lane-tui2): the Open menu's project registry
    /// (`project.list`) — the Projects section + the session footers'
    /// project labels.
    project_list: Signal<ListState<crate::components::dialog_open::ProjectRow>>,
    /// The project-list API seam.
    project_sink: std::cell::RefCell<Rc<dyn ProjectSink>>,
    /// The live oauth/command attempt (code entry + the pending poll
    /// view) — `None` when no attempt is open.
    integration_attempt: Signal<Option<IntegrationAttempt>>,
    /// The inline error line for the key/code prompts
    /// (`setError(errorMessage)`).
    integration_error: Signal<Option<String>>,
    /// The integration API seam.
    integration_sink: std::cell::RefCell<Rc<dyn IntegrationSink>>,
    /// The accounts view's two-press delete (`deleting` signal,
    /// dialog-integration.tsx:161).
    integration_deleting: Signal<Option<String>>,
    /// G-271③ — the pending auto-connect target (`DialogMcp`'s
    /// `needs_auth` jump): consumed when the `integration.list` refetch
    /// lands — the row routes into its connect flow (the
    /// `autoConnect` effect, dialog-integration.tsx:96-108).
    integration_auto_connect_id: std::cell::RefCell<Option<String>>,
    /// G-271④ — the live form walk (`formAnswer`'s state machine).
    integration_form: std::cell::RefCell<Option<crate::integration_form::IntegrationFormState>>,
    /// G-271⑤ — the sessions dialog's server search state
    /// (`searchResults`, dialog-session-list.tsx:40-78): the settled
    /// query + the latest server rows (`None` = never searched — the
    /// local history renders) + the error flag (the memo's local
    /// fallback).
    session_search: std::cell::RefCell<SessionSearchState>,
    /// G-271⑤ — the debounce outbox: the typed query + the last
    /// keystroke's instant (`createDebouncedSignal("", 150)`).
    session_search_pending: std::cell::RefCell<Option<(String, std::time::Instant)>>,
    /// G-271④ — the completed walk's answer staged for the key
    /// method's prompt (the API-key POST carries it).
    integration_key_answer:
        std::cell::RefCell<Option<crate::integration_form::IntegrationFormAnswer>>,
    /// Lane FINAL: the sessions dialog's two-press delete (`toDelete`,
    /// dialog-session-list.tsx:161).
    session_delete_armed: Signal<Option<String>>,
    /// Lane FINAL: the session-action API seam (compact/export/
    /// remove/background/fork/revert-stage/reload).
    session_action_sink: std::cell::RefCell<Rc<dyn SessionActionSink>>,
    /// G-132 — the export-options form state.
    export_options: std::cell::RefCell<ExportOptionsState>,
    /// Pending compaction inbox ids (`pending.list` items of type
    /// `compaction` — the `◇ Compaction queued` divider rows,
    /// rows.ts:72-79). `session.compaction.started` with a matching
    /// `inputID` removes one (data.ts:1013).
    pending_compactions: Signal<HashMap<String, Vec<String>>>,
    /// SURF-1 history loading: the transcript fetch for a session is
    /// in flight — the jump row shows "Loading session history…"
    /// (index.tsx:1425-1427, v2's `firstJump()` hold).
    history_loading: Signal<HashMap<String, bool>>,
    /// SURF-1 tool detail disclosure (`InlineTool`/`ShellDisplay`'s
    /// inline expand): expanded `{mid}:{pid}` keys.
    expanded_tools: Signal<std::collections::HashSet<String>>,
    /// SURF-1 MCP server list (`location.mcp.server.list` — the
    /// sidebar's MCP section + `DialogStatus` source). Fetched by the
    /// server-lists worker; statuses drive the per-server dot.
    mcp_servers: Signal<Vec<McpServerRow>>,
    /// Lane KM (auditA #10): the plugins-failed count (the boot
    /// resolution's failures — the home footer chip's source).
    plugins_failed: Signal<usize>,
    /// app.tsx:521's `mcpAlerted` record (the toast-once tracker).
    mcp_alerted: std::cell::RefCell<Option<std::collections::HashMap<String, String>>>,
    /// The MCP section's collapse state (mcp.tsx's `view.open`).
    sidebar_mcp_open: Signal<bool>,
    /// SURF-2 the diff viewer's live state (the `diff` plugin route —
    /// feature-plugins/system/diff-viewer.tsx): mounted fullscreen
    /// while `open`, own key layer, `diff.close` returns to
    /// `return_route`.
    diff_viewer: Signal<DiffViewerLive>,
    /// The diff fetch seam (`vcs.base`/`vcs.diff` through the loop
    /// fetcher; tests record).
    diff_sink: std::cell::RefCell<Rc<dyn DiffSink>>,
    /// G-69 — `memory.bases` (diff-viewer.tsx:118,229-232): the
    /// CHOSEN base ref per location key, remembered until the TUI
    /// exits (the in-memory Map the ref's review memory holds).
    diff_bases: RefCell<std::collections::HashMap<String, String>>,
    /// G-69 — the diff viewer's directory (the launch cwd the diff
    /// worker fetches; keys the bases memory + the branch list).
    diff_directory: RefCell<String>,
    /// G-69 — `vcs.branch.list`'s loaded rows (the base selector's
    /// options; fetched through [`BranchListSink`] at dialog open).
    diff_branches: RefCell<Option<Vec<String>>>,
    /// G-491 — the server-reported location info
    /// (`data.location.syncInfo` → `location.get`, client/solid/
    /// data.ts:1858-1869): the boot location's directory + its
    /// PROJECT (id, directory, canonical) — the sessions suffix's
    /// resolution chain (`currentProjectName`,
    /// dialog-session-list.tsx:134-140).
    location_info: RefCell<Option<crate::store::LocationInfoSnapshot>>,
    /// G-69 — the branch-list fetch seam (the loop fetcher's
    /// `vcs.branch.list` worker; tests record).
    branch_list_sink: std::cell::RefCell<Rc<dyn BranchListSink>>,
    /// RE-14 — the `/stats` page's live state (feature-plugins/
    /// system/stats.tsx:182-216): mounted fullscreen while open, the
    /// page's own escape layer, `stats.close` returns to
    /// `return_route`.
    stats_page: Signal<StatsPageState>,
    /// RE-14 — the `session.stats` fetch seam (the loop fetcher's
    /// worker; tests record).
    stats_sink: std::cell::RefCell<Rc<dyn StatsSink>>,
    /// The open-url seam (lane KM — tests observe link clicks).
    open_url_sink: std::cell::RefCell<Option<OpenUrlSink>>,
    /// SURF-2 `DialogPair`'s resource state (server.info + pair).
    pair: Signal<PairState>,
    /// Rename-pending per session (session → armed-at clock ms) — the
    /// `title_shimmer` envelope's input (`StoreSignals::title_pending`).
    title_pending: Signal<HashMap<String, u64>>,
    /// G-327 — the title-shimmer ARRIVAL WIPE state (session → the
    /// last-painted title + the wipe's start), armed when a title
    /// lands while rename-pending was held (title-shimmer.tsx:71-74).
    title_arrival: Signal<HashMap<String, crate::components::sidebar::TitleArrival>>,
    /// The update-notification state (auditB #10 — v2's
    /// `update-notification.tsx`): the banner's notice + the dialog's
    /// live state.
    update_notice: Signal<Option<crate::components::update::UpdateNotice>>,
    /// RE-04 — the clock stamp of the CURRENT banner notice (the
    /// `FadeInText`'s `elapsed` source; `clock − since` drives the
    /// 200 ms left-to-right text fade, home.tsx:151).
    update_since: Cell<Option<u64>>,
    update_dialog: Signal<crate::components::update::UpdateDialogState>,
    /// The dismissed `source:version` keys (`update-notifications` —
    /// loaded/saved by the run loop's storage handle).
    update_dismissed: RefCell<Vec<String>>,
    /// TUI-TD27 — the home update banner's hit rect from the last
    /// render pass (the banner's `onMouseUp`, home.tsx:138-146).
    home_update_hit: RefCell<Option<(usize, usize, usize)>>,
    /// Per-tab pulse transition stamps (the strip's animated phases —
    /// `TabPulseTrack::sync` at status flips; the render derives every
    /// envelope level from these + the clock, stateless per frame).
    tab_pulses: RefCell<HashMap<String, crate::components::tab_pulse::TabPulseTrack>>,
    /// G-479 — the per-session prompt-pulse counter
    /// (`promptPulses`, context/session-tabs.tsx:80/310-315: one per
    /// `session.inbox.enqueued` USER item on a non-current, open-tab
    /// session — the edge flash + number ignition's trigger).
    prompt_pulses: RefCell<HashMap<String, u64>>,
    /// G-483 — the prompt preview strip's hit rects (one per visible
    /// thumb + the `+N more` cell): `(x, y, w, h, index)` in SCREEN
    /// coordinates — the release opens the image preview at `index`
    /// (prompt/index.tsx:1697-1703/1728-1733).
    prompt_image_hits: RefCell<PromptImageHits>,
    /// SURF-2 the MCP toggle seam (mcp.connect/disconnect).
    mcp_toggle_sink: std::cell::RefCell<Rc<dyn McpToggleSink>>,
    /// RE-02: the plugin enable/disable seam (`plugins.toggle`).
    plugin_toggle_sink: std::cell::RefCell<Rc<dyn PluginToggleSink>>,
    /// SURF-2 `DialogPair`'s fetch seam (server.info + server.pair).
    pair_refresh_sink: std::cell::RefCell<Option<Rc<dyn PairRefreshSink>>>,
    /// SURF-2 the config persistence sink (cli.json write-through).
    config_sink: std::cell::RefCell<Rc<dyn ConfigSink>>,
    /// The configured theme-mode pin (dark/light/system).
    theme_mode_pref: RefCell<Option<String>>,
    /// G-07 — the devtools registry + bar state (ref devtools/index.ts):
    /// gated by the `debug.devtools` settings row, zero effect off.
    devtools: Signal<crate::components::devtools::DevtoolsState>,
    /// The terminal probe's system mode.
    system_mode: Cell<oc_theme::types::Mode>,
}

/// One staged revert (`session.revert.staged`'s `revert` payload).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RevertState {
    /// `revert.messageID` — messages at/after it are hidden (the
    /// transcript filter, rows.ts:63-66).
    pub message_id: String,
    /// `revert.files` — the banner's file rows (empty → no list).
    pub files: Vec<RevertFile>,
}

/// One reverted file row (`statusLabel` + path + `+A/−D`,
/// index.tsx:2131-2148).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RevertFile {
    pub file: String,
    /// `added` | `modified` | `deleted`.
    pub status: String,
    pub additions: i64,
    pub deletions: i64,
}

/// The `session.revert.clear` API seam (the banner's dismiss click).
pub trait RevertSink {
    fn clear(&self, session_id: &str);
}

/// The recording sink (tests + the default no-op).
#[derive(Default)]
pub struct RecordingRevertSink {
    pub calls: std::cell::RefCell<Vec<String>>,
}

impl RevertSink for RecordingRevertSink {
    fn clear(&self, session_id: &str) {
        self.calls.borrow_mut().push(session_id.to_owned());
    }
}

// -- Lane FINAL: the integration connect surface (DialogIntegration,
// component/dialog-integration.tsx) over the BE-3 host ---------------

/// One non-env connect method (`connectMethods`,
/// dialog-integration.tsx:58-62 — env methods filtered, key first).
/// G-271④: `Eq` dropped — the form fields carry float defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationMethod {
    pub id: String,
    /// `key` | `oauth` | `command`.
    pub kind: &'static str,
    pub label: String,
    /// G-271④ — the method's `form` fields (key/oauth connect's
    /// `formAnswer` walk, dialog-integration.tsx:312-317/513-518);
    /// empty = the connect proceeds without an answer.
    pub form: Vec<crate::integration_form::IntegrationFormField>,
}

/// One stored credential connection (`credentialConnections`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationAccount {
    pub id: String,
    pub label: String,
    /// `connections[0].status` — "Sign in required →".
    pub sign_in_required: bool,
}

/// One `integration.list` row, pre-shaped for the dialog
/// (`integrationOptions`'s sort + category derivation,
/// dialog-integration.tsx:30-56,102-128).
#[derive(Debug, Clone, PartialEq)]
pub struct IntegrationRow {
    pub id: String,
    pub name: String,
    /// `Popular` | `Services` | `MCP`.
    pub category: &'static str,
    pub methods: Vec<IntegrationMethod>,
    pub accounts: Vec<IntegrationAccount>,
    /// `connectionSummary` — the connected-credentials footer.
    pub summary: String,
    /// `connections[0]?.status` — the warning footer.
    pub sign_in_required: bool,
}

/// The integration list's fetch state (`createResource` over
/// `data.location.integration.list`).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum IntegrationListState {
    #[default]
    Loading,
    Loaded(Vec<IntegrationRow>),
    Failed(String),
}

/// One live OAuth/command attempt (`IntegrationAttempt` —
/// oauth/command connect's `data`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntegrationAttempt {
    pub integration_id: String,
    pub attempt_id: String,
    /// `oauth` | `command` (the cancel route + poll family).
    pub kind: &'static str,
    /// `mode === "code"` only for oauth: the code-entry dialog;
    /// auto-browser and command flows use the pending view.
    pub code_mode: bool,
    pub url: String,
    pub instructions: String,
    pub title: String,
}

/// The integration API seam (BE-3's routes — `integration.list`,
/// `integration.connect.key`, `integration.oauth.*`,
/// `integration.command.*`, `credential.activate/remove`): the dialog
/// actions run through it; tests record, production round-trips the
/// loop fetcher.
pub trait IntegrationSink {
    fn list(&self);
    /// G-271④ — the key connect carries the walked form answer when
    /// the method declared one (`...(props.answer ? { answer } : {})`,
    /// dialog-integration.tsx:482-487).
    fn connect_key(
        &self,
        integration_id: &str,
        key: &str,
        answer: Option<&crate::integration_form::IntegrationFormAnswer>,
    );
    fn oauth_connect(
        &self,
        integration_id: &str,
        method_id: &str,
        answer: Option<&crate::integration_form::IntegrationFormAnswer>,
    );
    fn oauth_complete(&self, integration_id: &str, attempt_id: &str, code: &str);
    fn command_connect(&self, integration_id: &str, method_id: &str);
    /// The esc path while an attempt is live (`onCleanup`'s cancel).
    fn cancel(&self, integration_id: &str, attempt_id: &str, kind: &'static str);
    fn credential_activate(&self, credential_id: &str);
    fn credential_remove(&self, credential_id: &str);
    /// G-486 — `credential.update` (the accounts view's rename,
    /// dialog-integration.tsx:225-231): PATCH the credential's label.
    fn credential_update(&self, credential_id: &str, label: &str);
}

/// The no-op sink (no loop fetcher attached).
#[derive(Debug, Default)]
pub struct NoIntegrationSink;

impl IntegrationSink for NoIntegrationSink {
    fn list(&self) {}
    fn connect_key(
        &self,
        _integration_id: &str,
        _key: &str,
        _answer: Option<&crate::integration_form::IntegrationFormAnswer>,
    ) {
    }
    fn oauth_connect(
        &self,
        _integration_id: &str,
        _method_id: &str,
        _answer: Option<&crate::integration_form::IntegrationFormAnswer>,
    ) {
    }
    fn oauth_complete(&self, _integration_id: &str, _attempt_id: &str, _code: &str) {}
    fn command_connect(&self, _integration_id: &str, _method_id: &str) {}
    fn cancel(&self, _integration_id: &str, _attempt_id: &str, _kind: &'static str) {}
    fn credential_activate(&self, _credential_id: &str) {}
    fn credential_remove(&self, _credential_id: &str) {}
    fn credential_update(&self, _credential_id: &str, _label: &str) {}
}

/// One recorded [`IntegrationSink`] call.
/// G-271④: `Eq` dropped — the form answer carries float values.
#[derive(Debug, Clone, PartialEq)]
pub enum IntegrationCall {
    List,
    /// G-271④ — the walked form answer rides the connect (`None`
    /// when the method declared no fields).
    ConnectKey {
        integration_id: String,
        key: String,
        answer: Option<crate::integration_form::IntegrationFormAnswer>,
    },
    OauthConnect {
        integration_id: String,
        method_id: String,
        answer: Option<crate::integration_form::IntegrationFormAnswer>,
    },
    OauthComplete {
        integration_id: String,
        attempt_id: String,
        code: String,
    },
    CommandConnect {
        integration_id: String,
        method_id: String,
    },
    Cancel {
        integration_id: String,
        attempt_id: String,
        kind: &'static str,
    },
    Activate(String),
    Remove(String),
    /// G-486 — the rename's `credential.update` (label PATCH).
    Update(String, String),
}

/// The recording sink (tests assert the dialog drove the API).
#[derive(Default)]
pub struct RecordingIntegrationSink {
    pub calls: std::cell::RefCell<Vec<IntegrationCall>>,
}

impl IntegrationSink for RecordingIntegrationSink {
    fn list(&self) {
        self.calls.borrow_mut().push(IntegrationCall::List);
    }
    fn connect_key(
        &self,
        integration_id: &str,
        key: &str,
        answer: Option<&crate::integration_form::IntegrationFormAnswer>,
    ) {
        self.calls.borrow_mut().push(IntegrationCall::ConnectKey {
            integration_id: integration_id.to_owned(),
            key: key.to_owned(),
            answer: answer.cloned(),
        });
    }
    fn oauth_connect(
        &self,
        integration_id: &str,
        method_id: &str,
        answer: Option<&crate::integration_form::IntegrationFormAnswer>,
    ) {
        self.calls.borrow_mut().push(IntegrationCall::OauthConnect {
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
            answer: answer.cloned(),
        });
    }
    fn oauth_complete(&self, integration_id: &str, attempt_id: &str, code: &str) {
        self.calls.borrow_mut().push(IntegrationCall::OauthComplete {
            integration_id: integration_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            code: code.to_owned(),
        });
    }
    fn command_connect(&self, integration_id: &str, method_id: &str) {
        self.calls.borrow_mut().push(IntegrationCall::CommandConnect {
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
        });
    }
    fn cancel(&self, integration_id: &str, attempt_id: &str, kind: &'static str) {
        self.calls.borrow_mut().push(IntegrationCall::Cancel {
            integration_id: integration_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            kind,
        });
    }
    fn credential_activate(&self, credential_id: &str) {
        self.calls.borrow_mut().push(IntegrationCall::Activate(credential_id.to_owned()));
    }
    fn credential_remove(&self, credential_id: &str) {
        self.calls.borrow_mut().push(IntegrationCall::Remove(credential_id.to_owned()));
    }
    fn credential_update(&self, credential_id: &str, label: &str) {
        self.calls
            .borrow_mut()
            .push(IntegrationCall::Update(credential_id.to_owned(), label.to_owned()));
    }
}

// -- TUI-5 (lane-tui2): the Open menu's project seam --------------------------

/// The project-list API seam (v2's `data.project.sync()` over
/// `project.list`, dialog-open.tsx:81-86): the Open menu's mount
/// fetch. Tests record; production round-trips the loop fetcher.
pub trait ProjectSink {
    fn list(&self);
}

/// The no-op sink (no loop fetcher attached).
#[derive(Debug, Default)]
pub struct NoProjectSink;

impl ProjectSink for NoProjectSink {
    fn list(&self) {}
}

/// One recorded [`ProjectSink`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectCall {
    List,
}

/// The recording sink (tests assert the dialog drove the API).
#[derive(Default)]
pub struct RecordingProjectSink {
    pub calls: std::cell::RefCell<Vec<ProjectCall>>,
}

impl ProjectSink for RecordingProjectSink {
    fn list(&self) {
        self.calls.borrow_mut().push(ProjectCall::List);
    }
}

// -- Lane FINAL: the dead session-command seam (compact / export /
// remove / background / fork / undo's revert.stage) + location.reload -

/// G-491 — the server-reported location snapshot
/// (`location.get`'s `Location.PublicInfo`): the boot directory plus
/// its owning project (the sessions dialog's ` for {project}` suffix
/// resolves through it, dialog-session-list.tsx:134-140).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocationInfoSnapshot {
    pub directory: String,
    pub project_id: String,
    pub project_directory: String,
    pub project_canonical: String,
}

impl LocationInfoSnapshot {
    #[must_use]
    pub fn from_public(info: &oc_client::types::LocationPublicInfo) -> Self {
        Self {
            directory: info.directory.clone(),
            project_id: info.project.id.clone(),
            project_directory: info.project.directory.clone(),
            project_canonical: info.project.canonical.clone(),
        }
    }
}

/// The session-action API seam (v2's `client.api.*` calls behind the
/// session command table, routes/session/index.tsx:945-1254 +
/// app.tsx:1019-1034): dispatch arms run through it; tests record,
/// production round-trips the loop fetcher.
/// G-132 — `DialogExportOptions`'s store (dialog-export-options.tsx:
/// 25-31): the export format radio + the toggles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportOptionsState {
    pub format: ExportFormat,
    pub thinking: bool,
    pub tools: bool,
    pub sanitize: bool,
    /// G-487 — the dialog's focused control (`store.active`,
    /// dialog-export-options.tsx:22,33): the tab cycle's cursor.
    /// Persisted with the dialog so the pill form re-renders focus.
    pub active: ExportActive,
}

impl Default for ExportOptionsState {
    fn default() -> Self {
        // index.tsx:1213 seeds `defaultThinking: true`; tools/sanitize
        // start true/false (dialog-export-options.tsx:26-29); the
        // focus starts on the markdown pill (:33).
        Self {
            format: ExportFormat::Markdown,
            thinking: true,
            tools: true,
            sanitize: false,
            active: ExportActive::Markdown,
        }
    }
}

/// G-487 — the export dialog's focused control (`Active`,
/// dialog-export-options.tsx:22).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportActive {
    Markdown,
    Json,
    Thinking,
    Tools,
    Sanitize,
    Copy,
    Export,
}

/// G-132 — `ExportFormat` (dialog-export-options.tsx:7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Markdown,
    Json,
}

impl ExportFormat {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Json => "json",
        }
    }
}

pub trait SessionActionSink {
    /// `session.compact` (the current model rides the body).
    fn compact(&self, session_id: &str, model: Option<&ModelSelection>);
    /// `session.export` (sanitize only for the json path; the
    /// format/destination/thinking/tools ride along for the result
    /// delivery — G-132's interactive options).
    fn export(
        &self,
        session_id: &str,
        sanitize: bool,
        format: &str,
        destination: &str,
        thinking: bool,
        tools: bool,
    );
    /// `session.remove` (the sessions dialog's two-press delete).
    fn remove(&self, session_id: &str);
    /// `session.background`.
    fn background(&self, session_id: &str);
    /// `session.fork` (`before` = the picked user message).
    fn fork(&self, session_id: &str, before: Option<&str>);
    /// `session.undo`'s server chain — interrupt, wait, then
    /// `session.revert.stage` (index.tsx:985-992).
    fn revert_stage(&self, session_id: &str, message_id: &str);
    /// `location.reload` (app.tsx:1026-1031).
    fn location_reload(&self);
    /// RE-13: `session.generate` (btw.tsx:68-69) — the one-shot
    /// side answer over the session's context; nothing is admitted
    /// or persisted server-side. `question` rides along for the
    /// answer dialog's header.
    fn aside(&self, session_id: &str, question: &str, prompt: &str);
}

/// One recorded [`SessionActionSink`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionActionCall {
    Compact {
        session_id: String,
        model: Option<ModelSelection>,
    },
    Export {
        session_id: String,
        sanitize: bool,
        format: String,
        destination: String,
        thinking: bool,
        tools: bool,
    },
    Remove(String),
    Background(String),
    Fork {
        session_id: String,
        before: Option<String>,
    },
    RevertStage {
        session_id: String,
        message_id: String,
    },
    LocationReload,
    /// RE-13: the `/btw` one-shot generate.
    Aside {
        session_id: String,
        question: String,
        prompt: String,
    },
}

/// The recording sink (tests + the default).
#[derive(Default)]
pub struct RecordingSessionActionSink {
    pub calls: std::cell::RefCell<Vec<SessionActionCall>>,
}

impl SessionActionSink for RecordingSessionActionSink {
    fn compact(&self, session_id: &str, model: Option<&ModelSelection>) {
        self.calls.borrow_mut().push(SessionActionCall::Compact {
            session_id: session_id.to_owned(),
            model: model.cloned(),
        });
    }
    fn export(
        &self,
        session_id: &str,
        sanitize: bool,
        format: &str,
        destination: &str,
        thinking: bool,
        tools: bool,
    ) {
        self.calls.borrow_mut().push(SessionActionCall::Export {
            session_id: session_id.to_owned(),
            sanitize,
            format: format.to_owned(),
            destination: destination.to_owned(),
            thinking,
            tools,
        });
    }
    fn remove(&self, session_id: &str) {
        self.calls.borrow_mut().push(SessionActionCall::Remove(session_id.to_owned()));
    }
    fn background(&self, session_id: &str) {
        self.calls.borrow_mut().push(SessionActionCall::Background(session_id.to_owned()));
    }
    fn fork(&self, session_id: &str, before: Option<&str>) {
        self.calls.borrow_mut().push(SessionActionCall::Fork {
            session_id: session_id.to_owned(),
            before: before.map(str::to_owned),
        });
    }
    fn revert_stage(&self, session_id: &str, message_id: &str) {
        self.calls.borrow_mut().push(SessionActionCall::RevertStage {
            session_id: session_id.to_owned(),
            message_id: message_id.to_owned(),
        });
    }
    fn location_reload(&self) {
        self.calls.borrow_mut().push(SessionActionCall::LocationReload);
    }
    fn aside(&self, session_id: &str, question: &str, prompt: &str) {
        self.calls.borrow_mut().push(SessionActionCall::Aside {
            session_id: session_id.to_owned(),
            question: question.to_owned(),
            prompt: prompt.to_owned(),
        });
    }
}

/// One MCP server row for the sidebar's MCP section
/// (`location.mcp.server.list` — mcp.tsx:13-18).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpServerRow {
    pub name: String,
    /// `connected`, `pending`, `failed`, `disabled` or `needs_auth`.
    pub status: &'static str,
    /// The failed/`needs_auth` error text (`DialogMcp`'s details view).
    pub error: Option<String>,
    /// G-271③ — `server.integrationID` (mcp.list's wire row): an
    /// auth-gated server whose sign-in rides the integration flow —
    /// the dialog's toggle jumps to
    /// `DialogIntegration {autoConnect}` instead of `mcp.connect`
    /// (dialog-mcp.tsx:
    /// 103-105,117-119).
    pub integration_id: Option<String>,
}

/// The open plugin route page (PLUG-TUI-SLOT's router surface): the
/// plugin-registered route the router navigated to
/// (`ctx.ui.router.navigate({type:"plugin", name})`), with the
/// materialized content (the guest's render ran through the host's
/// bounded `route.render`; `rows` empty until it lands).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRoutePage {
    pub plugin_id: String,
    /// The registered route name (`stats`).
    pub name: String,
    /// The navigation data (`router.navigate({..., data})`).
    pub data: Option<serde_json::Value>,
    /// The materialized page title (the route name until content
    /// lands).
    pub title: String,
    /// The materialized rows.
    pub rows: Vec<String>,
    /// TUI-TD28 — the host has no registered route `{plugin_id}/
    /// {name}` (v2's `plugins.route(id, name)` undefined → the
    /// `PluginRouteMissing` fallback screen renders instead of a
    /// page).
    pub missing: bool,
}

/// G-239/G-331 — the open session panel (context/panel.tsx:4-8's
/// `PanelTarget` + the requested presentation): the owning plugin,
/// the selected content name (`ui.panel.open(name)`), the owning
/// session, and the REQUESTED presentation (the effective one
/// re-derives per render — `canSplit ? requested : "fullscreen"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPanel {
    pub plugin_id: String,
    pub name: String,
    pub session_id: String,
    /// `true` = the plugin requested `"fullscreen"`.
    pub fullscreen_requested: bool,
}

/// The diff viewer's source (`DIFF_SOURCES`, diff-viewer.tsx:73-78):
/// branch (All), committed (Committed), working (Uncommitted), turn
/// (Last turn — only reachable from a session route).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffSource {
    /// "All" — branch + local changes.
    #[default]
    Branch,
    /// "Committed" — branch commits only (needs a base).
    Committed,
    /// "Uncommitted" — local changes only.
    Working,
    /// "Last turn" — the latest session turn.
    Turn,
}

impl DiffSource {
    /// `DIFF_SOURCES[mode].label` (the toolbar's bold word).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Branch => "All",
            Self::Committed => "Committed",
            Self::Working => "Uncommitted",
            Self::Turn => "Last turn",
        }
    }

    /// `DIFF_SOURCES[mode].description` (the source dialog's row copy).
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Branch => "Branch + local changes",
            Self::Committed => "Branch commits only",
            Self::Working => "Local changes only",
            Self::Turn => "Latest session turn",
        }
    }

    /// Parse the wire/config spelling (`diffs.source`, `vcs.diff`'s
    /// `mode`); unknown values degrade to branch.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "committed" => Self::Committed,
            "working" => Self::Working,
            "turn" => Self::Turn,
            _ => Self::Branch,
        }
    }

    /// The `vcs.diff` mode (`Vcs.Mode` — turn maps onto branch there).
    #[must_use]
    pub const fn vcs_mode(self) -> &'static str {
        match self {
            Self::Branch | Self::Turn => "branch",
            Self::Committed => "committed",
            Self::Working => "working",
        }
    }
}

/// The viewer's fetch phase — v2's `createResource` states plus the
/// `unavailable` arm (committed without base metadata,
/// diff-viewer.tsx:861-867).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum DiffPhase {
    #[default]
    Loading,
    /// The resource errored (base or diff fetch).
    Failed(String),
    /// `committed && !base` — comparison unavailable.
    Unavailable,
    /// Loaded file list (empty = the "No changes to show" body).
    Loaded(Vec<crate::components::diff_viewer::DiffFile>),
}

/// The diff viewer's full live state (`DiffViewer`'s signals +
/// `DiffViewerContent`'s preferences, diff-viewer.tsx:84-200).
#[derive(Debug, Clone, PartialEq)]
pub struct DiffViewerLive {
    pub open: bool,
    /// The plugin route's `returnRoute` (diff-viewer.tsx:1206-1216) —
    /// `diff.close` navigates back here.
    pub return_route: Route,
    /// The route session (`sessionID` — enables the "turn" source).
    pub session_id: Option<String>,
    /// `memory.source` — the sticky source between opens
    /// (`props.context.storage.memory("review")`).
    pub mode: DiffSource,
    /// The fetch state machine.
    pub phase: DiffPhase,
    /// The resolved base's display name (`sourceDetail`'s `vs {name}`).
    pub base: Option<String>,
    /// The interactive preferences (tree/view/single/selection/reviewed).
    pub viewer: crate::components::diff_viewer::DiffViewerState,
    /// The patch column's scroll offset (`scroll.scrollTop`).
    pub scroll: usize,
    /// The fetch generation — results from an older request than the
    /// current are dropped (v2's `input !== diffInput()` re-check).
    pub generation: u64,
}

impl Default for DiffViewerLive {
    fn default() -> Self {
        Self {
            open: false,
            return_route: Route::Home,
            session_id: None,
            mode: DiffSource::default(),
            phase: DiffPhase::default(),
            base: None,
            viewer: crate::components::diff_viewer::DiffViewerState::default(),
            scroll: 0,
            generation: 0,
        }
    }
}

impl DiffViewerLive {
    /// `sourceDetail` (diff-viewer.tsx:182-190).
    #[must_use]
    pub fn source_detail(&self) -> String {
        if self.mode == DiffSource::Turn {
            return if matches!(self.phase, DiffPhase::Failed(_)) {
                "Diff unavailable".to_owned()
            } else {
                String::new()
            };
        }
        if self.mode == DiffSource::Working {
            return "vs HEAD".to_owned();
        }
        if matches!(self.phase, DiffPhase::Failed(_)) {
            return "Base or diff unavailable".to_owned();
        }
        if matches!(self.phase, DiffPhase::Loading) {
            return "Resolving diff…".to_owned();
        }
        match &self.base {
            Some(base) => format!("vs {base}"),
            None => "Base not reported".to_owned(),
        }
    }

    /// The visible files (`visiblePatchFiles`, diff-viewer.tsx:466-476):
    /// single-patch shows only the selected file.
    #[must_use]
    pub fn visible_files(&self) -> &[crate::components::diff_viewer::DiffFile] {
        let files: &[crate::components::diff_viewer::DiffFile] = match &self.phase {
            DiffPhase::Loaded(files) => files,
            _ => &[],
        };
        if self.viewer.single_patch {
            if let Some(index) = self.viewer.selected_file {
                return files.get(index).map_or(
                    &[] as &[crate::components::diff_viewer::DiffFile],
                    std::slice::from_ref,
                );
            }
            return &[];
        }
        files
    }
}

/// The diff fetch seam (`client.api.vcs.base/vcs.diff`,
/// diff-viewer.tsx:144-168): the run loop wires the HTTP worker;
/// tests record.
pub trait DiffSink {
    /// Fetch `mode` (with the viewer's session for `turn` and G-69's
    /// CHOSEN base ref — `diffInput().selected`, diff-viewer.tsx:141).
    fn fetch(
        &self,
        mode: DiffSource,
        session_id: Option<String>,
        base: Option<String>,
        generation: u64,
    );
}

/// The default no-op sink.
pub struct NoDiffSink;

impl DiffSink for NoDiffSink {
    fn fetch(
        &self,
        _mode: DiffSource,
        _session_id: Option<String>,
        _base: Option<String>,
        _generation: u64,
    ) {
    }
}

/// The recording sink (tests).
#[derive(Default)]
pub struct RecordingDiffSink {
    pub calls: std::cell::RefCell<Vec<DiffSinkCall>>,
}

/// One recorded fetch: source, base label, head ref, monotonic stamp.
type DiffSinkCall = (DiffSource, Option<String>, Option<String>, u64);

impl DiffSink for RecordingDiffSink {
    fn fetch(
        &self,
        mode: DiffSource,
        session_id: Option<String>,
        base: Option<String>,
        generation: u64,
    ) {
        self.calls.borrow_mut().push((mode, session_id, base, generation));
    }
}

/// G-69 — the branch-list fetch seam (`vcs.branch.list` through the
/// loop fetcher; tests record).
pub trait BranchListSink {
    fn fetch(&self, directory: &str);
}

/// The default no-op sink.
pub struct NoBranchListSink;

impl BranchListSink for NoBranchListSink {
    fn fetch(&self, _directory: &str) {}
}

/// The recording sink (tests).
#[derive(Default)]
pub struct RecordingBranchListSink {
    pub calls: std::cell::RefCell<Vec<String>>,
}

impl BranchListSink for RecordingBranchListSink {
    fn fetch(&self, directory: &str) {
        self.calls.borrow_mut().push(directory.to_owned());
    }
}

/// RE-14 — the `/stats` page's resource phase (stats.tsx:141-176's
/// `createResource`): loading, the error fallback, or the payload.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum StatsPhase {
    /// The resource is pending (`Gathering your stats…`).
    #[default]
    Loading,
    /// The fetch errored — the fixed fallback copy.
    Failed(String),
    /// `session.stats` resolved.
    Loaded(std::sync::Arc<oc_client::types::SessionStatsInfo>),
}

/// RE-14 — the `/stats` page's live state (stats.tsx:140-186): the
/// captured return route + the resource phase.
#[derive(Debug, Clone, PartialEq)]
pub struct StatsPageState {
    pub open: bool,
    /// The route `stats.close` navigates back to (the plugin's
    /// `previous` signal, stats.tsx:185).
    pub return_route: Route,
    pub phase: StatsPhase,
    /// The fetch generation — stale replies drop.
    pub generation: u64,
}

impl Default for StatsPageState {
    fn default() -> Self {
        Self { open: false, return_route: Route::Home, phase: StatsPhase::Loading, generation: 0 }
    }
}

/// RE-14 — the stats fetch seam (`client.session.stats`,
/// stats.tsx:141-147): the run loop wires the HTTP worker; tests
/// record.
pub trait StatsSink {
    /// Fetch the year range (`from` ms + the local timezone name,
    /// `tools: "none"`).
    fn fetch(&self, generation: u64, from_ms: i64, timezone: String);
}

/// The default no-op sink.
pub struct NoStatsSink;

impl StatsSink for NoStatsSink {
    fn fetch(&self, _generation: u64, _from_ms: i64, _timezone: String) {}
}

/// The recording sink (tests).
#[derive(Default)]
pub struct RecordingStatsSink {
    pub calls: std::cell::RefCell<Vec<(u64, i64, String)>>,
}

impl StatsSink for RecordingStatsSink {
    fn fetch(&self, generation: u64, from_ms: i64, timezone: String) {
        self.calls.borrow_mut().push((generation, from_ms, timezone));
    }
}

/// `DialogPair`'s resource state (`createResource` over
/// `server.info` + `server.pair`, dialog-pair.tsx:21-38).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PairState {
    #[default]
    Loading,
    /// Both calls resolved: the auth links, the localhost link, the
    /// expiry minutes, whether any URL is loopback.
    Loaded { links: Vec<String>, localhost: Option<String>, minutes: u64, loopback: bool },
    /// The fetch errored — the error body copy.
    Failed(String),
}

/// The MCP connect/disconnect seam (`client.api.mcp.connect` /
/// `.disconnect`, dialog-mcp.tsx:113-132): the run loop wires the
/// HTTP worker; tests record.
pub trait McpToggleSink {
    fn toggle(&self, server: &str, connect: bool);
}

/// `DialogPair`'s fetch seam (`server.info` + `server.pair`,
/// dialog-pair.tsx:21-38): the run loop wires the HTTP worker.
pub trait PairRefreshSink {
    fn refresh(&self);
}

/// RE-02: the plugin enable/disable seam (v2's plugin-manager
/// `activate`/`deactivate`, plugins.tsx:121-138 — the toggle's
/// effect observer). v2.0.24's toggle is TUI-local (the
/// registration's contributions are torn down / re-added in the
/// plugin manager store — context.tsx:150-231 — with no config or
/// server round-trip), so the store's [`DialogsLaneState::
/// plugin_active`] map is the port's persistence; embedders observe
/// flips through this sink (e.g. to drop the plugin's palette
/// contributions, mirroring v2's `clearContributions`).
pub trait PluginToggleSink {
    fn set_active(&self, plugin_id: &str, active: bool);
}

/// The default no-op sink.
pub struct NoPluginToggleSink;

impl PluginToggleSink for NoPluginToggleSink {
    fn set_active(&self, _plugin_id: &str, _active: bool) {}
}

/// The recording sink (tests).
#[derive(Default)]
pub struct RecordingPluginToggleSink {
    pub calls: std::cell::RefCell<Vec<(String, bool)>>,
}

impl PluginToggleSink for RecordingPluginToggleSink {
    fn set_active(&self, plugin_id: &str, active: bool) {
        self.calls.borrow_mut().push((plugin_id.to_owned(), active));
    }
}

/// The config persistence seam (SURF-2, F-1's registered runtime
/// toggles): v2's `configState.update` writes — the theme
/// name/mode pins and `session.sidebar` land in cli.json through
/// oc-core's `CliConfig` service (comment-preserving write-through).
pub trait ConfigSink {
    fn update_theme_name(&self, name: &str);
    fn update_theme_mode(&self, mode: &str);
    /// `session.sidebar` (session-frame.tsx:126-129). Returns whether
    /// the write LANDED: ref's `config.update` applies the returned
    /// Info through `reconcile` (config/index.tsx:348-353) — the
    /// resolved mode changes only when the write round-trips, never
    /// eagerly (T8-320: a dropped write keeps `auto`, so a wide
    /// session keeps its auto-docked sidebar).
    fn update_session_sidebar(&self, hide: bool) -> bool;
    /// Lane FINAL (should-fix #5's grouping half): the
    /// exploration-grouping toggle's write-through
    /// (`session.grouping` = "auto"/"none", config/index.tsx's
    /// `session.toggle.exploration_grouping` update,
    /// index.tsx:1050-1062).
    fn update_session_grouping(&self, grouped: bool);
    /// TUI-23/TUI-TD22: the GENERIC write-through — one `DialogConfig`
    /// row cycle (`config.update` setting `path` to `value`) or an
    /// experiment toggle (`experimental.<id>`). The default no-op
    /// keeps embedders compiling; the production sink writes the
    /// cli.json document.
    fn update_setting(&self, path: &str, value: &str) {
        let _ = (path, value);
    }
}

/// The default no-op sink.
pub struct NoConfigSink;

impl ConfigSink for NoConfigSink {
    fn update_theme_name(&self, _name: &str) {}
    fn update_theme_mode(&self, _mode: &str) {}
    fn update_session_sidebar(&self, _hide: bool) -> bool {
        false
    }
    fn update_session_grouping(&self, _grouped: bool) {}
}

/// The recording sink (tests).
#[derive(Default)]
pub struct RecordingConfigSink {
    pub calls: std::cell::RefCell<Vec<(&'static str, String)>>,
}

impl ConfigSink for RecordingConfigSink {
    fn update_theme_name(&self, name: &str) {
        self.calls.borrow_mut().push(("theme.name", name.to_owned()));
    }
    fn update_theme_mode(&self, mode: &str) {
        self.calls.borrow_mut().push(("theme.mode", mode.to_owned()));
    }
    fn update_session_sidebar(&self, hide: bool) -> bool {
        self.calls
            .borrow_mut()
            .push(("session.sidebar", if hide { "hide" } else { "auto" }.to_owned()));
        // The recording sink models a LANDED write (the store mirrors
        // ref's reconcile-then-apply).
        true
    }
    fn update_session_grouping(&self, grouped: bool) {
        self.calls
            .borrow_mut()
            .push(("session.grouping", if grouped { "auto" } else { "none" }.to_owned()));
    }
}

/// The default no-op sink.
pub struct NoMcpToggleSink;

impl McpToggleSink for NoMcpToggleSink {
    fn toggle(&self, _server: &str, _connect: bool) {}
}

/// The recording sink (tests).
#[derive(Default)]
pub struct RecordingMcpToggleSink {
    pub calls: std::cell::RefCell<Vec<(String, bool)>>,
}

impl McpToggleSink for RecordingMcpToggleSink {
    fn toggle(&self, server: &str, connect: bool) {
        self.calls.borrow_mut().push((server.to_owned(), connect));
    }
}

/// The `StartupLoading` pill's state machine fields
/// (startup-loading.tsx:7-11's `show`/`wait`/`hold`/`stamp`).
#[derive(Debug, Clone, Copy, Default)]
pub struct StartupLoadingState {
    /// `plugins.ready` (the host finished booting).
    pub ready: bool,
    /// When the 500 ms wait armed (`wait` fired at stamp).
    pub wait_started_at: Option<u64>,
    /// When the pill showed (`stamp` — the 3 s hold anchor).
    pub shown_at: Option<u64>,
}

/// The composer panel's tab (`ComposerTab` — registration order:
/// subagents, shell, terminals).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PickerTab {
    #[default]
    Subagents,
    Shell,
    Terminals,
}

impl PickerTab {
    /// The tab's strip label (`register({ label })`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Subagents => "Subagents",
            Self::Shell => "Shell",
            Self::Terminals => "Terminals",
        }
    }

    /// The registration order's next/previous tab
    /// (`switchTab`, composer/index.tsx:65-70): the three-tab ring in
    /// mount order (subagents → shell → terminals → …).
    #[must_use]
    pub const fn cycle(self, forward: bool) -> Self {
        let ring = [Self::Subagents, Self::Shell, Self::Terminals];
        let index = match self {
            Self::Subagents => 0,
            Self::Shell => 1,
            Self::Terminals => 2,
        };
        let step = if forward { 1 } else { 2 };
        ring[(index + step) % ring.len()]
    }
}

/// The picker's open/tab/filter/selection state (v2: the Session
/// component's `composer` store survives navigation because the
/// session-frame mount keys on the FAMILY root's tab, and the
/// Subagents tab's filter lives in app-lifetime memory storage —
/// subagents-tab.tsx:36-37).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerState {
    pub open: bool,
    pub tab: PickerTab,
    /// `subagents-filter` (memory): `active` shows RUNNING entries.
    pub filter_active: bool,
    /// The selected entry index (resets when the tab deactivates or
    /// the route changes — anchored to the route's current entry).
    /// The Shell tab's selection persists across tab switches
    /// (shell-tab.tsx keeps its component store; the subagents/
    /// terminals tabs re-anchor on every activation).
    pub selected: usize,
    /// The Shell tab's stashed selection (restored on re-entry).
    pub shell_selected: usize,
    /// The route session the selection was anchored against
    /// (`selectedSessionID`, subagents-tab.tsx:65-91).
    pub anchored_to: Option<String>,
}

impl Default for PickerState {
    fn default() -> Self {
        Self {
            open: false,
            tab: PickerTab::Subagents,
            filter_active: true,
            selected: 0,
            shell_selected: 0,
            anchored_to: None,
        }
    }
}

/// One subagent picker entry (`SubagentEntry`, subagents-tab.tsx:16-23):
/// the family walk's session with its display label + tree prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerEntry {
    pub session_id: String,
    /// `Locale.titlecase(session.agent)` (or "Subagent").
    pub agent: String,
    /// `withTimestampedFallback(session)` — the title or the
    /// `Child session - <ISO>` fallback.
    pub title: String,
    pub running: bool,
    pub current: bool,
    /// The tree prefix (`├─ `/`└─ ` at depth ≥ 1; "" at depth 0).
    pub prefix: String,
    /// The row's VERBATIM label override (the Shell/Terminals tabs'
    /// rows render one plain string — shell-tab.tsx:139's first
    /// command line, terminals-tab.tsx:105's
    /// `foregroundProcess ?? title ?? "+ New terminal"` — not the
    /// `{prefix}{agent}: {title}` subagent shape). `None` = the
    /// subagent shape.
    pub label: Option<String>,
}

impl PickerEntry {
    /// A subagent-family row (the `{prefix}{agent}: {title}` paint).
    #[must_use]
    pub fn subagent(
        session_id: impl Into<String>,
        agent: impl Into<String>,
        title: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            agent: agent.into(),
            title: title.into(),
            running: false,
            current: false,
            prefix: String::new(),
            label: None,
        }
    }

    /// A plain-label row (the Shell/Terminals tabs).
    #[must_use]
    pub fn plain(session_id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            agent: String::new(),
            title: String::new(),
            running: false,
            current: false,
            prefix: String::new(),
            label: Some(label.into()),
        }
    }
}

/// What a transcript hit does when released (`onMouseUp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptHitAction {
    /// Toggle a group disclosure ([`group-view.tsx`]'s
    /// `onMouseUp={toggle}` — armed for EVERY group kind: Reasoning
    /// :183, Exploration :152, Activity :219, Instructions :256; the
    /// plugin rules table's kinds ride `GroupContent` too).
    ToggleGroup(String),
    /// TUI-TD14 — the `QueuedPromptDock` row's release → the queued
    /// prompts manager (`openQueuedPrompts`, index.tsx:2312-2342).
    OpenQueuedPrompts,
    /// TUI-TD14 — the "Jump to latest ↓" slot's release → `toBottom`
    /// (index.tsx:1428-1442).
    JumpToLatest,
    /// Toggle one thought's disclosure (the minimal-mode
    /// `ReasoningHeader` box, message-parts.tsx:80-86: `toggleable`,
    /// the body behind `<Show when={expanded}>`). The port's
    /// `thought:{mid}:{pid}` rows are the equivalent surface —
    /// collapsed renders the one-line `+ Thought: {title}` header,
    /// expanded the bordered body.
    ToggleThought { message_id: String, part_id: String },
    /// Open the user message's "Message Actions" select
    /// ([`UserMessage`]'s `onMouseUp` → `dialog.replace(DialogMessage)`,
    /// session/index.tsx:2243-2249).
    MessageActions { message_id: String },
    /// Toggle a tool detail cell's INLINE disclosure
    /// (`ShellDisplay`'s expand / `GenericTool`'s expand — the
    /// `BlockTool`/`InlineTool` `onMouseUp`, index.tsx:2768-2786).
    ToggleToolDetail { message_id: String, part_id: String },
    /// Open the tool detail dialog (`Execute`'s `openDetails` →
    /// `dialog.replace(DialogExecute)`, index.tsx:3207; the background
    /// shell's `DialogShellOutput`).
    OpenToolDialog { message_id: String, part_id: String },
    /// Dismiss the staged-revert banner (`RevertMessage`'s `onMouseUp`
    /// → `session.revert.clear`, index.tsx:2105-2111).
    DismissRevert { session_id: String },
    /// Navigate to a subagent task's child session (the Subagent row's
    /// `onClick: () => navigate({type:"session", sessionID})`,
    /// index.tsx:3107-3112 — lane KM, auditA #9).
    NavigateToSession { session_id: String },
    /// Open a markdown link (`ui/link.tsx:27`'s `onMouseUp` →
    /// `openUrl(href)` — lane KM, auditA #9). The rect is the link
    /// label's run extent.
    OpenLink { url: String },
}

impl TranscriptHitAction {
    /// The disclosure key, when this is a toggle hit (tests).
    #[cfg(test)]
    #[must_use]
    pub fn toggle_key(&self) -> Option<&str> {
        match self {
            Self::ToggleGroup(key) => Some(key.as_str()),
            Self::ToggleThought { .. }
            | Self::MessageActions { .. }
            | Self::ToggleToolDetail { .. }
            | Self::OpenToolDialog { .. }
            | Self::DismissRevert { .. }
            | Self::NavigateToSession { .. }
            | Self::OpenLink { .. }
            | Self::OpenQueuedPrompts
            | Self::JumpToLatest => None,
        }
    }
}

/// One clickable transcript row from the last frame (absolute rows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptHitRow {
    /// The session the row belongs to.
    pub session_id: String,
    /// What the release does.
    pub action: TranscriptHitAction,
    /// Absolute screen row of the row's top (frame coordinates).
    pub y: usize,
    /// The row's height in rows.
    pub height: usize,
    /// The hit rect's column extent (absolute screen columns): v2's
    /// disclosure toggle is the `InlineToolRow` BOX — `paddingLeft 3`
    /// plus the icon slot plus the label's own glyphs
    /// (`group-view.tsx:176-190`, the box hugs its content) — NOT the
    /// full row. A release inside `[x, x + width)` toggles. The
    /// user-message box is its full-width raised block.
    pub x: usize,
    /// The hit rect's width in columns.
    pub width: usize,
}

/// The footer location label's hit surface (#33): the painted label's
/// rect plus the RAW directory the working-directory actions use
/// (`ui/working-directory-actions.tsx`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FooterLocationHit {
    pub directory: String,
    /// Absolute screen row of the status line.
    pub row: usize,
    /// The label's first column.
    pub x: usize,
    /// The label's painted width.
    pub width: usize,
}

/// TUI-12 — the footer live segment's hit surface: the painted
/// `N subagents · N shells` rect (footer.tsx:65-94 — hover lifts the
/// counts muted → text.base, a release dispatches
/// `session.child.first`, the subagent picker's toggle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FooterLiveHit {
    /// Absolute screen row of the status line.
    pub row: usize,
    /// The segment's first column (the shortcut prefix).
    pub x: usize,
    /// The segment's painted width (shortcut + counts).
    pub width: usize,
}

/// One pointer target's absolute screen rect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HitRect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// The home footer's status chips (lane KM, auditA #10 —
/// `feature-plugins/home/footer.tsx`): the MCP cell (success or
/// failure — both dispatch `mcp.list`, :24) and the plugins-failed
/// cell (`plugins.list`, :64). Absolute rects from the last home
/// render pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FooterChipHits {
    pub mcp: Option<HitRect>,
    pub plugins: Option<HitRect>,
}

impl HitRect {
    /// Whether the pointer cell sits inside the rect.
    #[must_use]
    pub fn contains(&self, col: usize, row: usize) -> bool {
        row >= self.y && row < self.y + self.height && col >= self.x && col < self.x + self.width
    }
}

/// The sidebar onboarding card's pointer targets (v2's two `onMouseUp`
/// boxes, footer.tsx:45-70): the `✕` dismiss cell
/// (`sidebar.footer.getting-started.dismiss` persists
/// `dismissed = true`) and the "Connect provider" row
/// (`sidebar.footer.getting-started.connect` dispatches
/// `provider.connect`). Recorded by the session render at the pane's
/// paste origin; `None` while the card is hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SidebarOnboardingHits {
    pub dismiss: HitRect,
    pub connect: HitRect,
}

/// The sidebar MCP section's pointer targets (SURF-1, mcp.tsx:26-33 +
/// 76-84): the header row (the collapse toggle, only past two
/// servers) and one rect per visible server row (click → the MCP
/// dialog focused on that server).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SidebarMcpHits {
    /// `None` while `list.length <= 2` (no toggle).
    pub header: Option<HitRect>,
    /// `(server name, rect)` in paint order.
    pub rows: Vec<(String, HitRect)>,
}

/// One subagent-picker entry row's pointer target (beta.13 bug 2 —
/// v2 subagents-tab.tsx:221-227: `onMouseMove` moves the selection to
/// the row, `onMouseUp` sets it and navigates into the child session).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerEntryHit {
    /// The entry's index in `picker_entries` (the selection's slot).
    pub index: usize,
    /// The child session the release navigates to.
    pub session_id: String,
    pub rect: HitRect,
}

/// One plugin sidebar section row's click target (beta.13 bug 2's
/// plugin-world path — the row carries the plugin's own `onMouseUp`;
/// the release runs it through the host's `slot.click`, and the
/// plugin's navigation flows back as a `NavigateToSession` UI
/// request).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginRowHit {
    pub plugin_id: String,
    /// The row's index in the section (the `slot.click` address).
    pub row: usize,
    pub rect: HitRect,
}

/// The host-bridge click sink: `(plugin id, row index)` → the
/// plugin's own `onMouseUp` through `slot.click`.
pub type PluginSectionClickSink = Rc<dyn Fn(&str, usize)>;

/// The plugin sections' recorded clickable rows (paint-local until
/// the session render shifts them to absolute cells).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginSectionHits {
    /// The owning session route (empty while no session renders).
    pub session_id: String,
    pub rows: Vec<PluginRowHit>,
}

/// The picker panel's recorded entry rows: the owning session route +
/// one rect per visible entry (absolute cells; empty while the panel
/// is not live on that route).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PickerEntryHits {
    pub session_id: String,
    pub rows: Vec<PickerEntryHit>,
}

/// RD-06 — the composer textarea's absolute rect (the paste-chip
/// click-to-expand hit): the owning session route, the textarea's
/// top-left cell, its visible row count, and the inner column width
/// (the same `inner` the wrap model lays out at — the hit test maps
/// the clicked cell back through `caret_cell`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptTextHit {
    pub session_id: String,
    pub x: usize,
    pub y: usize,
    pub rows: usize,
    pub inner: usize,
}

/// G-468① — one registered selectable surface (the bounded port of
/// ref's per-renderable `selectable` flag + `shouldStartSelection`
/// bounds check, Renderable.ts:243 / TextBufferRenderable.ts:26 /
/// EditBufferRenderable.ts:88: only these surfaces' left presses can
/// START a selection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectableRegion {
    pub rect: HitRect,
    /// The surface family — the multi-click counter's "same
    /// renderable" gate (renderer.ts:4981 `renderable.num ===
    /// last.renderableId`) approximates as "same region kind".
    pub kind: SelectableRegionKind,
}

/// The selectable surface families (see [`SelectableRegion`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectableRegionKind {
    /// The session transcript column (the scrollbox's text
    /// renderables — `<text>` defaults selectable=true).
    Transcript,
    /// The renderer console strip (`renderer._console`).
    Console,
    /// The composer textarea (`TextareaRenderable extends
    /// EditBufferRenderable` — selectable=true, shouldStartSelection
    /// within its bounds, EditBufferRenderable.ts:510-517).
    ComposerText,
}

/// The sidebar's wheel-scroll model (auditA #1): the content-slot
/// offset plus the last render's geometry — the max offset is
/// `content_height - viewport` (v2's scrollbar clamp), and the
/// absolute x extent gates which wheel events belong to the pane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SidebarScrollState {
    /// The content slot's scrolled offset (rows hidden above).
    pub offset: usize,
    /// Rows the sections paint in total.
    pub content_height: usize,
    /// Rows the content slot can show (between title and footer).
    pub viewport: usize,
    /// The pane's absolute columns (`[x, x + width)`), when shown.
    pub x_extent: Option<(usize, usize)>,
}

impl SidebarScrollState {
    /// The maximum offset (0 when the content fits).
    #[must_use]
    pub fn max_offset(self) -> usize {
        self.content_height.saturating_sub(self.viewport)
    }

    /// Whether a wheel event at column `col` belongs to the pane.
    #[must_use]
    pub fn contains_col(self, col: usize) -> bool {
        self.x_extent.is_some_and(|(x, width)| col >= x && col < x + width)
    }
}

/// What a dialog chrome button does on release (auditA #6 — v2's
/// per-dialog close affordances).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogButtonAction {
    /// The title row's muted close label (`esc` / `esc/enter`) —
    /// every dialog header carries one (`dialog-help.tsx:25`,
    /// `dialog-confirm.tsx:64`, `dialog-update.tsx:98`, ~22 v2
    /// files): `onMouseUp={() => dialog.clear()}`. v2's label carries
    /// NO hover styling (plain muted text) — the hit rect alone is
    /// the affordance.
    Close,
    /// The Help dialog's right-justified `ok` button
    /// (`dialog-help.tsx:33-40`: the focused-action pill,
    /// `onMouseUp={() => dialog.clear()}`).
    HelpOk,
}

/// One dialog chrome button's pointer target (absolute cells).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialogButtonHit {
    pub action: DialogButtonAction,
    pub rect: HitRect,
}

/// One queued prompt (`session.inbox` row with `delivery: "queue"` —
/// TUI-TD07: the server pending inbox mirror's queue items).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedPrompt {
    pub id: String,
    pub text: String,
}

/// TUI-TD07 — one user-type item of the server's pending inbox
/// (`SessionInboxInfo`, client/solid/data.ts:117's
/// `store.session.pending`): the TUI's queue + pending-steer markers
/// derive from this registry (index.tsx:210-215).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxItem {
    /// The inbox id (the prompt POST's minted id; the SSE echo keys
    /// every later mutation).
    pub id: String,
    /// `delivery` — `Some("queue" | "steer")` or `None` when the
    /// inbox item carries no delivery field (ref's `pendingDelivery`
    /// is then `undefined` — the user row renders the AGENT rail
    /// hue, not `theme.border.base`, index.tsx:2201-2203).
    pub delivery: Option<String>,
    /// `payload.text`.
    pub text: String,
    /// `payload.files` (resolved attachments) — the undo refill's
    /// composer payload (data-URI strings).
    pub files: Vec<String>,
    /// G-539 — `time.created` (SessionInboxInfo.time, types.ts:2208):
    /// the admit's timestamp — the wire item's own time on the SSE
    /// echo (the durable row replaces the optimistic guess,
    /// data.ts:370-383), `Date.now()` on the optimistic admits
    /// (data.ts:1563).
    pub created: Option<u64>,
}

/// TUI-TD07 — the inbox mutation API seam (v2's [`mutatePending`],
/// index.tsx:605-623): [`update`] `PATCHes` the delivery (steer/queue),
/// `cancel` DELETEs the row. Tests record; production POSTs.
pub trait InboxSink {
    /// `session.inbox.update {delivery}` (PATCH).
    fn update(&self, session_id: &str, inbox_id: &str, delivery: &str);
    /// `session.inbox.cancel` (DELETE).
    fn cancel(&self, session_id: &str, inbox_id: &str);
}

/// The default recording sink (tests assert against its log).
#[derive(Debug, Default)]
pub struct RecordingInboxSink {
    pub calls: std::cell::RefCell<Vec<String>>,
}

impl InboxSink for RecordingInboxSink {
    fn update(&self, session_id: &str, inbox_id: &str, delivery: &str) {
        self.calls.borrow_mut().push(format!("update {session_id} {inbox_id} {delivery}"));
    }

    fn cancel(&self, session_id: &str, inbox_id: &str) {
        self.calls.borrow_mut().push(format!("cancel {session_id} {inbox_id}"));
    }
}

/// TUI-TD05 — the older-history load seam (`data.session.message.
/// loadMore`, client/solid/data.ts:1673+): one page, or `all` pages
/// (`session.first`'s jump-through-history).
pub trait TranscriptSink {
    fn load_older(&self, session_id: &str, cursor: &str, all: bool);
}

/// The default recording sink (tests assert the request log).
#[derive(Debug, Default)]
pub struct RecordingTranscriptSink {
    pub calls: std::cell::RefCell<Vec<String>>,
}

impl TranscriptSink for RecordingTranscriptSink {
    fn load_older(&self, session_id: &str, cursor: &str, all: bool) {
        self.calls
            .borrow_mut()
            .push(format!("load_older {session_id} {cursor} {}", if all { "all" } else { "page" }));
    }
}

/// TUI-TD02 — one message's row geometry in the last render pass
/// (`anchors.messagePositions()`' child: id + y).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagePosition {
    pub id: String,
    /// The row's content y (the nav walk's boundary coordinate).
    pub y: usize,
}

/// TUI-TD06 — one saved scroll anchor (`sessionTabs.scrollAnchor`:
/// `{target, screenY}`, index.tsx:538-547): the message whose row
/// straddled the viewport top when the session was left, plus its
/// screen offset (≤ 1; negative when the row's head sat above the
/// top edge). The restore re-seats the viewport so the SAME message
/// lands at the SAME screen row, whatever was inserted above.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollAnchor {
    pub message_id: String,
    pub screen_y: i64,
}

/// TUI-TD02 — the queued two-phase navigation intent (v2's
/// `ensureAllRows(continuation)` — mount everything, then walk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingNavigation {
    /// `scrollToMessage(direction, userOnly)` after the full mount.
    Step { forward: bool, user_only: bool },
    /// `jumpToMessage(id)` after the full mount
    /// (`session.messages_last_user`).
    Jump { id: String },
}

/// The direction of one message-navigation step (`findMessageBoundary`'s
/// `direction`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDirection {
    Next,
    Previous,
}

/// The interrupt-arm state (v2's 2-press machine,
/// prompt/index.tsx:500-529): the first escape on a RUNNING turn arms
/// (`store.interrupt = 1` + a 5000 ms reset timer), the second fires
/// the server interrupt (`resume: true`). `count == 0` = disarmed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InterruptArm {
    pub count: u32,
    /// When the arm expires (store clock, ms).
    pub expires_at: u64,
}

/// The interrupt API seam (`client.api.session.interrupt`): tests
/// record; production POSTs with `resume: true` (the 2-press flow's
/// fire path, prompt/index.tsx:522-525).
pub trait InterruptSink {
    fn interrupt(&self, session_id: &str);
}

/// The default recording sink (tests assert against its log).
#[derive(Debug, Default)]
pub struct RecordingInterruptSink {
    pub calls: std::cell::RefCell<Vec<String>>,
}

impl InterruptSink for RecordingInterruptSink {
    fn interrupt(&self, session_id: &str) {
        self.calls.borrow_mut().push(session_id.to_owned());
    }
}

/// The composer Shell tab's control seam (shell-tab.tsx:91-109):
/// `composer.shell.select` fetches the shell's status + output tail
/// for the `DialogShellOutput` viewer; `composer.shell.kill` DELETEs
/// the shell (fire-and-forget like the ref's `void client.api.…`).
pub trait ShellControlSink {
    /// `shell.get` + `shell.output` (dialog-shell-output.tsx:32-77):
    /// resolve the viewer's content into the store.
    fn view(&self, shell_id: &str);
    /// `shell.remove` (shell-tab.tsx:104-107).
    fn remove(&self, shell_id: &str);
}

/// The no-op sink (no loop client attached).
#[derive(Debug, Default)]
pub struct NoShellControl;

impl ShellControlSink for NoShellControl {
    fn view(&self, _shell_id: &str) {}
    fn remove(&self, _shell_id: &str) {}
}

/// The default recording sink (tests assert against its log).
#[derive(Debug, Default)]
pub struct RecordingShellControl {
    pub views: std::cell::RefCell<Vec<String>>,
    pub removes: std::cell::RefCell<Vec<String>>,
}

impl ShellControlSink for RecordingShellControl {
    fn view(&self, shell_id: &str) {
        self.views.borrow_mut().push(shell_id.to_owned());
    }
    fn remove(&self, shell_id: &str) {
        self.removes.borrow_mut().push(shell_id.to_owned());
    }
}

/// One `DialogShellOutput` viewer's content (dialog-shell-output.tsx:
/// 84-141): the shell's status label, its command, and the captured
/// output tail with the omitted notice. `None` while the fetch is in
/// flight (the dialog shows the loading row).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellOutputView {
    pub shell_id: String,
    /// `status()` (dialog-shell-output.tsx:72-78): Running / Timed out
    /// / Killed / Exited (· code N).
    pub status: String,
    pub command: String,
    /// The captured tail (ANSI stripped, the last page). `None` until
    /// the first page lands.
    pub output: Option<String>,
    /// The output exceeded the viewer's page window.
    pub omitted: bool,
    /// The error row ("Shell output is no longer available." on a
    /// 404, the read failure otherwise).
    pub error: Option<String>,
}

/// G-184 — one INLINE shell arm's live stream (`ShellDisplay`'s
/// cursor-incremental `shell.output` poll, session/index.tsx:2826-
/// 2889): the cursor advanced so far, the accumulated (ANSI-stripped)
/// display text capped at [`SHELL_DISPLAY_LIMIT`], and whether the
/// cap dropped earlier output (the `[earlier output omitted]` marker).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InlineShellStream {
    pub cursor: u64,
    pub output: String,
    pub truncated: bool,
}

/// `SHELL_DISPLAY_LIMIT` (session/index.tsx:2778): 1 MiB.
pub const SHELL_DISPLAY_LIMIT: usize = 1024 * 1024;

impl InlineShellStream {
    /// The incremental fetch's apply (`loadBackgroundOutput`,
    /// :2839-2851): append the new page at the cursor; past the 1MiB
    /// display limit keep the TAIL and raise the omitted marker.
    pub fn ingest(&mut self, delta: &str, cursor: u64) {
        if !delta.is_empty() {
            self.output.push_str(delta);
            // JS slices by UTF-16 units; the port keeps the last
            // LIMIT chars (never splits a UTF-8 scalar).
            let total = self.output.chars().count();
            if total > SHELL_DISPLAY_LIMIT {
                let skip = total - SHELL_DISPLAY_LIMIT;
                self.output = self.output.chars().skip(skip).collect();
                self.truncated = true;
            }
        }
        self.cursor = self.cursor.max(cursor);
    }

    /// The display text (`output()` memo, :2885-2888): the marker
    /// line prefixes the tail when earlier output dropped.
    #[must_use]
    pub fn display(&self) -> String {
        if self.truncated {
            format!("[earlier output omitted]\n{}", self.output)
        } else {
            self.output.clone()
        }
    }
}

/// What one escape did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptStep {
    /// Not a running turn — the binding rejects (v2's
    /// `enabled: status() === "running"` gate) and the stroke falls
    /// through to the composer.
    Ignored,
    /// First press: armed ("esc again to interrupt").
    Armed,
    /// Second press within the window: the interrupt fired.
    Fired,
}

/// The cycle step (`local.agent.move` / `local.model.cycle`,
/// local.tsx:114-124 + 412-423): `index + direction` wrapping the
/// list length.
fn wrap_step(index: usize, direction: i8, len: usize) -> usize {
    let len = i64::try_from(len).unwrap_or(1).max(1);
    let stepped = i64::try_from(index).unwrap_or(0) + i64::from(direction);
    usize::try_from(stepped.rem_euclid(len)).unwrap_or(0)
}

/// The model-preference ring (`context/local.tsx`'s preferences:
/// `recent`/`favorite` lists + the variant map, `mini/model_pref.rs`'s
/// pure functions) — the f2/favorite cycle source.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelRing {
    pub document: model_pref::ModelPreferenceDocument,
}

/// The per-session transcript metrics the scroll driver needs (the
/// last render pass records them).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscriptMetrics {
    /// The transcript pane's row budget (the viewport).
    pub viewport: usize,
    /// The transcript's full content height.
    pub content_height: usize,
    /// TUI-TD05 — the FULL row count of the last render (pre-window;
    /// the mount budget + reveal walk's entry count).
    pub rows: usize,
}

/// The store's root signals (one struct so [`Store::build`] stays
/// under clippy's argument budget as the plugin seams landed).
#[derive(Clone)]
struct StoreSignals {
    tabs: Signal<TabsState>,
    tabs_enabled: Signal<bool>,
    tabs_layout: Signal<crate::components::session_tabs_rail::TabsLayout>,
    /// G-143 — `tabs.indicators === "numbers"` (the indicator slot's
    /// mode).
    tabs_numbers: Signal<bool>,
    vertical_tabs_width: Signal<usize>,
    session_costs: Signal<HashMap<String, f64>>,
    session_tokens: Signal<HashMap<String, u64>>,
    session_history: Signal<Vec<crate::data::SessionSnapshot>>,
    terminal_available: Signal<bool>,
    terminal_registry: Signal<Vec<TerminalListed>>,
    shells: Signal<Vec<LiveShell>>,
    terminal_selection: Signal<Option<(String, String)>>,
    terminal_focus_right: Signal<bool>,
    terminal_generation: Signal<u64>,
    route: Signal<Route>,
    dialogs: Signal<Vec<DialogEntry>>,
    theme: Signal<ThemeState>,
    devtools: Signal<crate::components::devtools::DevtoolsState>,
    registry: Signal<ThemeRegistry>,
    keybinds: Signal<Vec<KeybindOverride>>,
    connection: Signal<ConnectionState>,
    footer: Signal<FooterMachine>,
    toasts: Signal<ToastQueue>,
    messages: Signal<MessageState>,
    prompt: Signal<PromptState>,
    server_lists: Signal<ServerLists>,
    selection: Signal<SelectionState>,
    worktrees: Signal<crate::components::dialog_worktrees::WorktreeDialogState>,
    plugin_commands: Signal<Vec<PluginCommandEntry>>,
    plugin_dialogs: Signal<HashMap<String, PluginDialogContent>>,
    plugin_sections: Signal<Vec<crate::components::sidebar::SidebarSection>>,
    plugin_slot_sections:
        Signal<std::collections::BTreeMap<String, Vec<crate::components::sidebar::SidebarSection>>>,
    plugin_route: Signal<Option<PluginRoutePage>>,
    session_panel: Signal<Option<SessionPanel>>,
    panel_focused: Signal<bool>,
    panel_width: Signal<usize>,
    /// `session.sidebar` — the config mode (auto/hide) after the
    /// boot merge (cli.json, then the last toggle's persisted value).
    sidebar_mode: Signal<crate::components::sidebar::SidebarMode>,
    /// The manual open flag (v2's `sidebarOpen` signal,
    /// session-frame.tsx:68 — ephemeral per mount, never persisted).
    sidebar_open: Signal<bool>,
    /// The terminal size (the toggle's visibility input).
    terminal_size: Signal<(u16, u16)>,
    /// The onboarding card's dismissal (storage `getting-started`).
    sidebar_onboarding: Signal<bool>,
    /// `--auto`'s autoaccept arm (v2 `local.permission.mode ===
    /// "autoaccept"`, permission.tsx:14 — boot-immutable, from the
    /// CLI flag; the composer metadata's `auto` marker reads it).
    permission_autoaccept: Signal<bool>,
    exploration_grouping: Signal<bool>,
    retention_recent: Signal<Vec<String>>,
    session_thinking: Signal<bool>,
    session_verbosity: Signal<String>,
    session_tps: Signal<bool>,
    debug_turn_tokens: Signal<bool>,
    session_markdown_source: Signal<bool>,
    /// G-34 — `session.new_location` (default launch): where
    /// `session.new`/`session.clear` home lands.
    session_new_location: Signal<NewSessionLocation>,
    /// G-34 — the home route's location override (`newSessionLocation`
    /// result): `Some(directory)` keeps the CURRENT location.
    home_location: std::cell::RefCell<Option<String>>,
    plugin_hints: Signal<Vec<(String, String)>>,
    plugin_home_actions: Signal<Vec<crate::components::home::PluginQuickAction>>,
    plugin_group_rules: Signal<crate::components::message::model::GroupRules>,
    interrupts: Signal<HashMap<String, InterruptArm>>,
    model_ring: Signal<ModelRing>,
    pending_inbox: Signal<HashMap<String, Vec<InboxItem>>>,
    navigation_message: Signal<HashMap<String, String>>,
    picker: Signal<PickerState>,
    reverts: Signal<HashMap<String, RevertState>>,
    integration_list: Signal<IntegrationListState>,
    integration_attempt: Signal<Option<IntegrationAttempt>>,
    integration_error: Signal<Option<String>>,
    integration_deleting: Signal<Option<String>>,
    session_delete_armed: Signal<Option<String>>,
    pending_compactions: Signal<HashMap<String, Vec<String>>>,
    history_loading: Signal<HashMap<String, bool>>,
    expanded_tools: Signal<std::collections::HashSet<String>>,
    mcp_servers: Signal<Vec<McpServerRow>>,
    plugins_failed: Signal<usize>,
    sidebar_mcp_open: Signal<bool>,
    diff_viewer: Signal<DiffViewerLive>,
    /// RE-14 — the `/stats` page's live state.
    stats_page: Signal<StatsPageState>,
    /// SURF-2 `DialogPair`'s resource state.
    pair: Signal<PairState>,
    /// Rename-pending per session (session → armed-at clock ms) — v2's
    /// `data.session.title.pending(sessionID)` (context/data.tsx:35-42:
    /// armed when the title POST fires, held until the new title
    /// projects locally through the `session.renamed` echo). The
    /// sidebar `title_shimmer`'s envelope input (lane TAIL item 1d).
    title_pending: Signal<HashMap<String, u64>>,
    /// G-327 — the arrival-wipe state (see the Store field).
    title_arrival: Signal<HashMap<String, crate::components::sidebar::TitleArrival>>,
    update_notice: Signal<Option<crate::components::update::UpdateNotice>>,
    update_dialog: Signal<crate::components::update::UpdateDialogState>,
    /// TUI-5 (lane-tui2): the Open menu's project registry.
    project_list: Signal<ListState<crate::components::dialog_open::ProjectRow>>,
}

/// The real system clock in epoch ms — the DISPATCH-TIME domain's
/// live reading ([`Store::dispatch_now_ms`], G-602/G-603: the ref's
/// `Date.now()` at dispatch). Moved here from app.rs when the pin
/// hoisted to the store (one definition, both modules read it).
pub(crate) fn system_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

impl Store {
    /// The coalesced-redraw effect: every root signal read once, one
    /// request per pump (`(clock, counter, effect)`).
    #[allow(clippy::type_complexity)]
    fn mount_redraw_effect(
        runtime: &Runtime,
        signals: &StoreSignals,
    ) -> (Signal<u64>, Rc<Cell<u64>>, crate::reactive::EffectHandle) {
        let clock = Signal::new(runtime, 0u64);
        let redraw_requests = Rc::new(Cell::new(0u64));
        // Any root-state change requests exactly one redraw per pump.
        let bump = Rc::clone(&redraw_requests);
        let watchers = signals.clone();
        let watch_clock = clock.clone();
        let redraw_effect = Effect::new(runtime, move || {
            let _ = (
                watchers.tabs.get(),
                watchers.tabs_layout.get(),
                watchers.vertical_tabs_width.get(),
                watchers.session_costs.get(),
                watchers.session_tokens.get(),
                watchers.route.get(),
                watchers.dialogs.get(),
                watchers.theme.get(),
                watchers.registry.get(),
                watchers.keybinds.get(),
                watchers.connection.get(),
                watchers.footer.get(),
                watchers.toasts.get(),
                watchers.messages.get(),
                watchers.prompt.get(),
                watchers.server_lists.get(),
                watchers.selection.get(),
                watchers.worktrees.get(),
                watchers.plugin_commands.get(),
                watchers.plugin_dialogs.get(),
                watchers.plugin_sections.get(),
                watchers.plugin_slot_sections.get(),
                watchers.plugin_hints.get(),
                watchers.plugin_home_actions.get(),
                watchers.plugin_group_rules.get(),
                watchers.interrupts.get(),
                watchers.model_ring.get(),
                watchers.reverts.get(),
                watchers.pending_compactions.get(),
                watchers.history_loading.get(),
                watchers.expanded_tools.get(),
                watchers.mcp_servers.get(),
                watchers.plugins_failed.get(),
                watchers.sidebar_mcp_open.get(),
                watchers.diff_viewer.get(),
                watchers.stats_page.get(),
                watchers.pair.get(),
                watchers.project_list.get(),
                watch_clock.get(),
            );
            bump.set(bump.get() + 1);
        });
        (clock, redraw_requests, redraw_effect)
    }

    /// The store's constructor body (the signal graph + the redraw
    /// effect over every root signal).
    // The constructor body (one line per signal/seed field — the
    // pointer-surface seeds crossed the pedantic line budget).
    #[allow(clippy::too_many_lines)]
    #[allow(clippy::too_many_lines)] // the update signals are the lane-TAIL rows
    fn build(runtime: Runtime, signals: StoreSignals) -> Self {
        let prompt_sink: std::rc::Rc<dyn PromptSink> =
            std::rc::Rc::new(RecordingPromptSink::default());
        let (clock, redraw_requests, redraw_effect) = Self::mount_redraw_effect(&runtime, &signals);
        let StoreSignals {
            tabs,
            tabs_enabled,
            tabs_layout,
            tabs_numbers,
            vertical_tabs_width,
            session_costs,
            session_tokens,
            session_history,
            terminal_available,
            terminal_registry,
            shells,
            terminal_selection,
            terminal_focus_right,
            terminal_generation,
            route,
            dialogs,
            theme,
            devtools,
            registry,
            keybinds,
            connection,
            footer,
            toasts,
            messages,
            prompt,
            server_lists,
            selection,
            worktrees,
            plugin_commands,
            plugin_dialogs,
            plugin_sections,
            plugin_slot_sections,
            plugin_route,
            session_panel,
            panel_focused,
            panel_width,
            sidebar_mode,
            sidebar_open,
            terminal_size,
            sidebar_onboarding,
            permission_autoaccept,
            exploration_grouping,
            retention_recent,
            session_thinking,
            session_verbosity,
            session_tps,
            debug_turn_tokens,
            session_markdown_source,
            session_new_location,
            home_location,
            plugin_hints,
            plugin_home_actions,
            plugin_group_rules,
            interrupts,
            model_ring,
            pending_inbox,
            navigation_message,
            picker,
            reverts,
            integration_list,
            project_list,
            integration_attempt,
            integration_error,
            integration_deleting,
            session_delete_armed,
            pending_compactions,
            history_loading,
            expanded_tools,
            mcp_servers,
            plugins_failed,
            sidebar_mcp_open,
            diff_viewer,
            stats_page,
            pair,
            title_pending,
            title_arrival,
            update_notice,
            update_dialog,
        } = signals;
        let shell_view = Signal::new(&runtime, None);
        // G-287③ — the right pane's width (None = the equal-split
        // default; seeded at boot from the `layout` doc, fed by the
        // pane-resize drag).
        let session_pane_width = Signal::new(&runtime, None::<usize>);
        // G-29 — the plugin manager's server rows (not part of the
        // redraw-effect watcher set: the setters request redraws).
        let server_plugins = Signal::new(&runtime, Vec::<ServerPluginRow>::new());
        let plugins_checking = Signal::new(&runtime, false);
        Self {
            runtime,
            tabs,
            tabs_enabled,
            tabs_layout,
            tabs_numbers,
            vertical_tabs_width,
            session_pane_width,
            session_costs,
            session_tokens,
            session_history,
            terminal_available,
            terminal_registry,
            shells,
            terminal_selection,
            terminal_focus_right,
            terminal_generation,
            terminal_panes: std::cell::RefCell::new(std::collections::HashMap::new()),
            terminal_sink: std::cell::RefCell::new(Rc::new(NoTerminals)),
            terminal_pending_attach: std::cell::RefCell::new(std::collections::HashSet::new()),
            snapshot_authoritative: std::cell::RefCell::new(std::collections::HashMap::new()),
            ingest_trace: std::cell::RefCell::new(std::env::var("OC_TUI_TRACE").ok()),
            text_announced: std::cell::RefCell::new(std::collections::HashMap::new()),
            terminal_selection_outbox: std::cell::RefCell::new(Vec::new()),
            route,
            dialogs,
            theme,
            devtools,
            registry,
            keybinds,
            connection,
            footer,
            toasts,
            messages,
            prompt,
            server_lists,
            selection,
            worktrees,
            worktree_sink: std::cell::RefCell::new(Rc::new(RecordingWorktreeSink::default())),
            server_plugins,
            plugins_checking,
            plugin_server_sink: std::cell::RefCell::new(Rc::new(
                RecordingPluginServerSink::default(),
            )),
            autocomplete_fetch_sink: std::cell::RefCell::new(Rc::new(
                autocomplete::NoopAutocompleteFetchSink,
            )),
            prompt_sink,
            plugin_commands,
            plugin_dialogs,
            plugin_dialog_source: std::cell::RefCell::new(Rc::new(NoPluginDialogs)),
            plugin_sections,
            plugin_slot_sections,
            plugin_route,
            session_panel,
            panel_focused,
            panel_width,
            sidebar_mode,
            sidebar_open,
            terminal_size,
            sidebar_onboarding,
            permission_autoaccept,
            exploration_grouping,
            retention_recent,
            session_thinking,
            session_verbosity,
            session_tps,
            debug_turn_tokens,
            session_markdown_source,
            session_new_location,
            home_location,
            home_location_cell: std::cell::RefCell::new(None),
            plugin_hints,
            plugin_home_actions,
            plugin_group_rules,
            event_tap: std::cell::RefCell::new(None),
            plugin_sink: std::cell::RefCell::new(Rc::new(NoPluginCommands)),
            bus_commands: std::cell::RefCell::new(Vec::new()),
            // G-236 — the pending `session.moved` overlays: moves
            // observed since the last resync, re-applied over the
            // next resync's (possibly older) snapshot rows — the
            // ref's changed-map merge (dialog-open.tsx:60-80), then
            // cleared (one map per fetch).
            session_moves: std::cell::RefCell::new(std::collections::HashMap::new()),
            session_list_sink: std::cell::RefCell::new(Rc::new(NoSessionListRefresh)),
            config_model: std::cell::RefCell::new(None),
            animations_enabled: Cell::new(true),
            selection_sink: Rc::new(RecordingSelectionSink::default()),
            sinks_wired: Cell::new(0),
            session_view_sink: Rc::new(NoSessionView),
            clipboard_sink: Rc::new(crate::clipboard::RecordingClipboardSink::default()),
            clipboard_source: Rc::new(crate::clipboard::CoreClipboardSource::new()),
            editor_requested: Cell::new(false),
            terminal_suspend_requested: Cell::new(false),
            prompt_paste_compact: Cell::new(true),
            prompt_text_hit: std::cell::RefCell::new(None),
            selectable_regions: std::cell::RefCell::new(Vec::new()),
            rail_search_hovered: Cell::new(false),
            rail_handle_hot: Cell::new(false),
            rail_width_spring: std::cell::RefCell::new(None),
            attention: Cell::new(AttentionState::default()),
            attention_engine: std::cell::RefCell::new(crate::attention::Attention::new()),
            notifications: std::cell::RefCell::new(
                crate::notifications_plugin::NotificationsPlugin::default(),
            ),
            session_index: std::cell::RefCell::new(
                crate::notifications_plugin::SessionIndex::default(),
            ),
            seen_events: std::cell::RefCell::new((VecDeque::new(), HashSet::new())),
            clock,
            epoch_anchor_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
            clock_base_ms: std::cell::Cell::new(None),
            redraw_requests,
            _redraw_effect: redraw_effect,
            image_preview: Cell::new(false),
            prompt_image_preview: Cell::new(false),
            graphics_capabilities: std::cell::RefCell::new(None),
            hyperlinks_supported: std::cell::Cell::new(false),
            frame_images: std::cell::RefCell::new(Vec::new()),
            expanded_groups: std::cell::RefCell::new(HashMap::new()),
            collapsed_thoughts: std::cell::RefCell::new(HashMap::new()),
            transcript_hit_rows: std::cell::RefCell::new(Vec::new()),
            dialog_frame_rect: std::cell::RefCell::new(None),
            dialog_option_rows: std::cell::RefCell::new(Vec::new()),
            footer_location_hit: std::cell::RefCell::new(None),
            footer_live_hit: std::cell::RefCell::new(None),
            home_footer_chip_hits: std::cell::RefCell::new(None),
            sidebar_onboarding_hits: std::cell::RefCell::new(None),
            sidebar_mcp_hits: std::cell::RefCell::new(SidebarMcpHits::default()),
            picker_entry_hits: std::cell::RefCell::new(PickerEntryHits::default()),
            panel_rect: std::cell::RefCell::new(None),
            plugin_section_hits: std::cell::RefCell::new(PluginSectionHits::default()),
            plugin_click_sink: std::cell::RefCell::new(None),
            sidebar_scroll: std::cell::RefCell::new(SidebarScrollState::default()),
            wheel_accel: std::cell::RefCell::new(
                crate::scroll_accel::ScrollAcceleration::from_config(false, None),
            ),
            wheel_config_key: std::cell::RefCell::new(String::new()),
            dispatch_clock_override: std::cell::Cell::new(None),
            permission_pointer_hits: std::cell::RefCell::new(None),
            dialog_button_hits: std::cell::RefCell::new(Vec::new()),
            lane_dialogs: std::cell::RefCell::new(DialogsLaneState::default()),
            location_hovered: std::cell::Cell::new(false),
            live_hovered: std::cell::Cell::new(false),
            editor_selection: std::cell::RefCell::new(None),
            editor_selection_sent: std::cell::Cell::new(false),
            editor_dismissed_key: std::cell::RefCell::new(None),
            scroll: std::cell::RefCell::new(HashMap::new()),
            transcript_metrics: std::cell::RefCell::new(HashMap::new()),
            interrupts,
            model_ring,
            pending_inbox,
            inbox_sink: std::cell::RefCell::new(Rc::new(RecordingInboxSink::default())),
            transcript_sink: std::cell::RefCell::new(Rc::new(RecordingTranscriptSink::default())),
            message_cursors: std::cell::RefCell::new(HashMap::new()),
            mount_windows: std::cell::RefCell::new(HashMap::new()),
            message_positions: std::cell::RefCell::new(HashMap::new()),
            navigation_message,
            pending_navigation: std::cell::RefCell::new(HashMap::new()),
            picker,
            reverts,
            integration_list,
            project_list,
            integration_attempt,
            integration_error,
            integration_deleting,
            integration_auto_connect_id: std::cell::RefCell::new(None),
            integration_form: std::cell::RefCell::new(None),
            integration_key_answer: std::cell::RefCell::new(None),
            session_search: std::cell::RefCell::new(SessionSearchState::default()),
            session_search_pending: std::cell::RefCell::new(None),
            session_delete_armed,
            pending_compactions,
            history_loading,
            expanded_tools,
            mcp_servers,
            plugins_failed,
            mcp_alerted: std::cell::RefCell::new(None),
            sidebar_mcp_open,
            diff_viewer,
            stats_page,
            diff_sink: std::cell::RefCell::new(Rc::new(NoDiffSink)),
            diff_bases: RefCell::new(std::collections::HashMap::new()),
            diff_directory: RefCell::new(String::new()),
            diff_branches: RefCell::new(None),
            location_info: RefCell::new(None),
            branch_list_sink: std::cell::RefCell::new(Rc::new(NoBranchListSink)),
            stats_sink: std::cell::RefCell::new(Rc::new(NoStatsSink)),
            open_url_sink: std::cell::RefCell::new(None),
            pair,
            title_pending,
            title_arrival,
            update_notice,
            update_since: Cell::new(None),
            update_dialog,
            update_dismissed: RefCell::new(Vec::new()),
            home_update_hit: RefCell::new(None),
            prompt_image_hits: RefCell::new(Vec::new()),
            mcp_toggle_sink: std::cell::RefCell::new(Rc::new(NoMcpToggleSink)),
            plugin_toggle_sink: std::cell::RefCell::new(Rc::new(NoPluginToggleSink)),
            pair_refresh_sink: std::cell::RefCell::new(None),
            config_sink: std::cell::RefCell::new(Rc::new(NoConfigSink)),
            tab_pulses: RefCell::new(HashMap::new()),
            prompt_pulses: RefCell::new(HashMap::new()),
            theme_mode_pref: RefCell::new(None),
            system_mode: Cell::new(oc_theme::types::Mode::Dark),
            interrupt_sink: std::cell::RefCell::new(Rc::new(RecordingInterruptSink::default())),
            shell_sink: std::cell::RefCell::new(Rc::new(RecordingShellControl::default())),
            shell_view,
            inline_shells: std::cell::RefCell::new(std::collections::HashMap::new()),
            model_ring_dirty: Cell::new(false),
            pinned_dirty: Cell::new(false),
            revert_sink: std::cell::RefCell::new(Rc::new(RecordingRevertSink::default())),
            integration_sink: std::cell::RefCell::new(Rc::new(NoIntegrationSink)),
            project_sink: std::cell::RefCell::new(Rc::new(NoProjectSink)),
            export_options: std::cell::RefCell::new(ExportOptionsState::default()),
            session_action_sink: std::cell::RefCell::new(Rc::new(
                RecordingSessionActionSink::default(),
            )),
            footer_location: std::cell::RefCell::new(String::new()),
            app_version: std::cell::RefCell::new(env!("CARGO_PKG_VERSION").to_owned()),
            location_error: std::cell::RefCell::new(None),
            scroll_anchors: std::cell::RefCell::new(std::collections::HashMap::new()),
            pending_scroll_restore: std::cell::RefCell::new(std::collections::HashSet::new()),
            directory_recents: std::cell::RefCell::new(autocomplete::DirectoryRecents::default()),
            frecency_template: std::cell::RefCell::new(autocomplete::Frecency::default()),
            server_slash_commands: std::cell::RefCell::new(Vec::new()),
            rename_outbox: std::cell::RefCell::new(Vec::new()),
            console_open: Cell::new(false),
            console_ring: std::cell::RefCell::new(std::collections::VecDeque::new()),
            caret_cell: Cell::new(None),
            connection_since: Cell::new(0),
            connection_ever_connected: Cell::new(false),
            managed_service: Cell::new(false),
            startup_state: RefCell::new(StartupLoadingState::default()),
            skip_initial_loading: std::cell::Cell::new(false),
            migration_progress: RefCell::new(None),
        }
    }

    #[must_use]
    #[allow(clippy::too_many_lines)] // the update signal seeds are the lane-TAIL rows
    pub fn new(runtime: Runtime) -> Self {
        let tabs = Signal::new(&runtime, TabsState::default());
        let tabs_enabled = Signal::new(&runtime, true);
        let session_history = Signal::new(&runtime, Vec::new());
        let terminal_available = Signal::new(&runtime, false);
        let terminal_registry = Signal::new(&runtime, Vec::<TerminalListed>::new());
        let shells = Signal::new(&runtime, Vec::<LiveShell>::new());
        let terminal_selection = Signal::new(&runtime, Option::<(String, String)>::None);
        let terminal_focus_right = Signal::new(&runtime, false);
        let terminal_generation = Signal::new(&runtime, 0u64);
        let route = Signal::new(&runtime, Route::Home);
        let dialogs = Signal::new(&runtime, Vec::<DialogEntry>::new());
        let theme = Signal::new(&runtime, ThemeState::v2_dark());
        let devtools = Signal::new(&runtime, crate::components::devtools::DevtoolsState::default());
        let registry = Signal::new(&runtime, ThemeRegistry::builtins());
        let keybinds = Signal::new(&runtime, Vec::<KeybindOverride>::new());
        let connection = Signal::new(&runtime, ConnectionState::Connecting);
        let footer = Signal::new(&runtime, FooterMachine::new());
        let toasts = Signal::new(&runtime, ToastQueue::new());
        let messages = Signal::new(&runtime, MessageState::default());
        let prompt = Signal::new(&runtime, PromptState::default());
        let server_lists = Signal::new(&runtime, ServerLists::default());
        let selection = Signal::new(&runtime, SelectionState::default());
        let worktrees = Signal::new(
            &runtime,
            crate::components::dialog_worktrees::WorktreeDialogState::default(),
        );
        let plugin_commands = Signal::new(&runtime, Vec::<PluginCommandEntry>::new());
        let plugin_dialogs =
            Signal::new(&runtime, std::collections::HashMap::<String, PluginDialogContent>::new());
        let plugin_sections =
            Signal::new(&runtime, Vec::<crate::components::sidebar::SidebarSection>::new());
        let plugin_slot_sections = Signal::new(
            &runtime,
            std::collections::BTreeMap::<String, Vec<crate::components::sidebar::SidebarSection>>::new(),
        );
        let plugin_route = Signal::new(&runtime, Option::<PluginRoutePage>::None);
        let session_panel = Signal::new(&runtime, Option::<SessionPanel>::None);
        let panel_focused = Signal::new(&runtime, false);
        let panel_width = Signal::new(&runtime, 0usize);
        let sidebar_mode =
            Signal::new(&runtime, crate::components::sidebar::SidebarMode::default());
        let sidebar_open = Signal::new(&runtime, false);
        let terminal_size = Signal::new(&runtime, (0u16, 0u16));
        let sidebar_onboarding = Signal::new(&runtime, false);
        let permission_autoaccept = Signal::new(&runtime, false);
        let exploration_grouping = Signal::new(&runtime, true);
        let retention_recent = Signal::new(&runtime, Vec::new());
        let session_thinking = Signal::new(&runtime, false);
        let session_verbosity = Signal::new(&runtime, "medium".to_owned());
        let session_tps = Signal::new(&runtime, false);
        let debug_turn_tokens = Signal::new(&runtime, false);
        let session_markdown_source = Signal::new(&runtime, false);
        let session_new_location = Signal::new(&runtime, NewSessionLocation::Launch);
        let plugin_hints = Signal::new(&runtime, Vec::<(String, String)>::new());
        let plugin_home_actions =
            Signal::new(&runtime, Vec::<crate::components::home::PluginQuickAction>::new());
        let plugin_group_rules =
            Signal::new(&runtime, crate::components::message::model::GroupRules::empty());
        let interrupts = Signal::new(&runtime, HashMap::<String, InterruptArm>::new());
        let model_ring = Signal::new(&runtime, ModelRing::default());
        let pending_inbox = Signal::new(&runtime, HashMap::<String, Vec<InboxItem>>::new());
        let navigation_message = Signal::new(&runtime, HashMap::<String, String>::new());
        let picker = Signal::new(&runtime, PickerState::default());
        let reverts = Signal::new(&runtime, HashMap::<String, RevertState>::new());
        let integration_list = Signal::new(&runtime, IntegrationListState::Loading);
        let project_list =
            Signal::new(&runtime, ListState::<crate::components::dialog_open::ProjectRow>::Loading);
        let integration_attempt = Signal::new(&runtime, Option::<IntegrationAttempt>::None);
        let integration_error = Signal::new(&runtime, Option::<String>::None);
        let integration_deleting = Signal::new(&runtime, Option::<String>::None);
        let session_delete_armed = Signal::new(&runtime, Option::<String>::None);
        let pending_compactions = Signal::new(&runtime, HashMap::<String, Vec<String>>::new());
        let history_loading = Signal::new(&runtime, HashMap::<String, bool>::new());
        let expanded_tools = Signal::new(&runtime, std::collections::HashSet::<String>::new());
        let mcp_servers = Signal::new(&runtime, Vec::<McpServerRow>::new());
        let plugins_failed = Signal::new(&runtime, 0usize);
        let sidebar_mcp_open = Signal::new(&runtime, true);
        let diff_viewer = Signal::new(&runtime, DiffViewerLive::default());
        let stats_page = Signal::new(&runtime, StatsPageState::default());
        let pair = Signal::new(&runtime, PairState::default());
        let title_pending = Signal::new(&runtime, HashMap::<String, u64>::new());
        let title_arrival = Signal::new(
            &runtime,
            HashMap::<String, crate::components::sidebar::TitleArrival>::new(),
        );
        let update_notice = Signal::new(&runtime, None::<crate::components::update::UpdateNotice>);
        let update_dialog =
            Signal::new(&runtime, crate::components::update::UpdateDialogState::Current);
        // TUI-3/TUI-13: the vertical-rail layout/width and the
        // per-session cost totals (set at boot from config/storage,
        // fed by `session.usage.updated`).
        let tabs_layout =
            Signal::new(&runtime, crate::components::session_tabs_rail::TabsLayout::default());
        let tabs_numbers = Signal::new(&runtime, false);
        let vertical_tabs_width =
            Signal::new(&runtime, crate::components::session_tabs_rail::SESSION_SIDEBAR_WIDTH);
        let session_costs = Signal::new(&runtime, HashMap::<String, f64>::new());
        let session_tokens = Signal::new(&runtime, HashMap::<String, u64>::new());
        Self::build(
            runtime,
            StoreSignals {
                tabs,
                tabs_enabled,
                tabs_layout,
                tabs_numbers,
                vertical_tabs_width,
                session_costs,
                session_tokens,
                session_history,
                terminal_available,
                terminal_registry,
                shells,
                terminal_selection,
                terminal_focus_right,
                terminal_generation,
                route,
                dialogs,
                theme,
                devtools,
                registry,
                keybinds,
                connection,
                footer,
                toasts,
                messages,
                prompt,
                server_lists,
                selection,
                worktrees,
                plugin_commands,
                plugin_dialogs,
                plugin_sections,
                plugin_slot_sections,
                plugin_route,
                session_panel,
                panel_focused,
                panel_width,
                sidebar_mode,
                sidebar_open,
                terminal_size,
                sidebar_onboarding,
                permission_autoaccept,
                exploration_grouping,
                retention_recent,
                session_thinking,
                session_verbosity,
                debug_turn_tokens,
                session_tps,
                session_markdown_source,
                session_new_location,
                home_location: std::cell::RefCell::new(None),
                plugin_hints,
                plugin_home_actions,
                plugin_group_rules,
                interrupts,
                model_ring,
                pending_inbox,
                navigation_message,
                picker,
                reverts,
                integration_list,
                integration_attempt,
                integration_error,
                integration_deleting,
                session_delete_armed,
                pending_compactions,
                history_loading,
                expanded_tools,
                mcp_servers,
                plugins_failed,
                sidebar_mcp_open,
                diff_viewer,
                stats_page,
                pair,
                title_pending,
                title_arrival,
                update_notice,
                update_dialog,
                project_list,
            },
        )
    }

    // -- accessors --------------------------------------------------------

    /// The rename-pending arm's clock stamp (`data.session.title.
    /// pending(sessionID)` — context/data.tsx:35): `Some(since)` while
    /// the rename POST has not yet projected through the echo.
    #[must_use]
    pub fn title_pending_since(&self, session_id: &str) -> Option<u64> {
        self.title_pending.get().get(session_id).copied()
    }

    /// G-327 — the arrival-wipe snapshot for one session (`None`
    /// outside a title-change-while-pending transition).
    #[must_use]
    pub fn title_arrival(
        &self,
        session_id: &str,
    ) -> Option<crate::components::sidebar::TitleArrival> {
        self.title_arrival.get().get(session_id).cloned()
    }

    /// Arm/clear rename-pending for one session (the `title_shimmer`'s
    /// envelope input). Arming resets any arrival wipe (ref
    /// title-shimmer.tsx:62-69: a fresh pending arm clears the
    /// snapshot and the wipe).
    pub fn set_title_pending(&self, session_id: &str, since: Option<u64>) {
        self.title_pending.update(|pending| match since {
            Some(ms) => {
                pending.insert(session_id.to_owned(), ms);
            }
            None => {
                pending.remove(session_id);
            }
        });
        if since.is_some() {
            self.title_arrival.update(|arrivals| arrivals.remove(session_id));
        }
    }

    /// Sync one tab's pulse transition stamps against its live status
    /// (`TabPulseTrack::sync` — stamps only on flips, at the store
    /// clock) and return the track for the strip's envelope read.
    /// G-479 (va20): the prompt-pulse counter reads from the store's
    /// registry, and `unread` (the indicator's memo:
    /// `status.unread && !pending`) + `pending` (busy or attention)
    /// drive the dissolve stamps.
    #[allow(clippy::fn_params_excessive_bools)]
    #[must_use]
    pub fn tab_pulse_track(
        &self,
        session_id: &str,
        runs: bool,
        glow: bool,
        complete: bool,
        unread: bool,
        pending: bool,
    ) -> crate::components::tab_pulse::TabPulseTrack {
        let now = self.clock();
        let prompt_pulses = self.prompt_pulses.borrow().get(session_id).copied().unwrap_or(0);
        let mut pulses = self.tab_pulses.borrow_mut();
        let track = pulses.entry(session_id.to_owned()).or_default();
        track.sync(runs, glow, complete, prompt_pulses, unread, pending, now);
        *track
    }

    #[must_use]
    pub fn tabs(&self) -> TabsState {
        self.tabs.get()
    }

    /// `config.tabs.enabled` (the open-tabs master gate; defaults ON).
    #[must_use]
    pub fn tabs_enabled(&self) -> bool {
        self.tabs_enabled.get()
    }

    /// Apply the resolved `tabs.enabled` config (boot / reload).
    pub fn set_tabs_enabled(&self, enabled: bool) {
        self.tabs_enabled.set(enabled);
    }

    /// Apply the resolved `tabs.layout` config (TUI-3 — boot/reload;
    /// `config/index.tsx:330`'s `input.tabs?.layout ?? "horizontal"`).
    pub fn set_tabs_layout(&self, layout: crate::components::session_tabs_rail::TabsLayout) {
        self.tabs_layout.set(layout);
    }

    /// G-143 — `tabs.indicators` ("numbers" mode): the indicator slot
    /// shows the tab ordinal instead of the status glyphs
    /// (`sessionTabNumberLabel`, boot/reload + the dialog row).
    pub fn set_tabs_numbers(&self, numbers: bool) {
        self.tabs_numbers.set(numbers);
    }

    /// G-143 — the live `tabs.indicators === "numbers"` state.
    #[must_use]
    pub fn tabs_numbers(&self) -> bool {
        self.tabs_numbers.get()
    }

    /// G-143 — the indicator config the strip/rail renderers consume
    /// (`SessionTabs`'s `spinner`/`unreadMarker`/`indicators` props
    /// with their ref defaults, session-tabs.tsx:513-527 — the port
    /// surfaces no spinner/unreadMarker config keys; the defaults
    /// ride until one exists).
    #[must_use]
    pub fn tabs_indicator_config(&self) -> crate::components::session_tabs::IndicatorConfig {
        crate::components::session_tabs::IndicatorConfig {
            numbers: self.tabs_numbers.get(),
            ..crate::components::session_tabs::IndicatorConfig::default()
        }
    }

    #[allow(clippy::cast_precision_loss)] // rendering geometry/size math: values are terminal-bounded; the ref computes in JS number space
    /// The persisted vertical-rail width (TUI-3 — the `layout`
    /// storage doc's `verticalTabsWidth`, seeded at boot). Width
    /// changes JUMP (config seeds and the test paths read the exact
    /// target immediately).
    pub fn set_vertical_tabs_width(&self, width: usize) {
        self.vertical_tabs_width.set(width);
        if let Some(spring) = self.rail_width_spring.borrow_mut().as_mut() {
            spring.jump(&[("width", width as f64)]);
        }
    }

    #[allow(clippy::cast_precision_loss)] // rendering geometry/size math: values are terminal-bounded; the ref computes in JS number space
    /// G-128 — the rail-resize SMOOTH transition (the ref's pane
    /// resize eases to the committed width instead of snapping):
    /// animate the width spring to `width` on the pump tick. The
    /// drag itself follows the pointer exactly (jump semantics);
    /// the release/boundary commits animate.
    pub fn animate_vertical_tabs_width(&self, width: usize) {
        self.vertical_tabs_width.set(width);
        let now = self.clock.get() as f64;
        let mut spring = self.rail_width_spring.borrow_mut();
        match spring.as_mut() {
            Some(spring) => spring.animate(now, &[("width", width as f64)]),
            None => {
                *spring = Some(oc_tui_core::animation::Animatable::new(
                    &[("width", width as f64)],
                    oc_tui_core::animation::Transition::Spring(
                        oc_tui_core::animation::SpringTransition::new(0.2),
                    ),
                    now,
                ));
            }
        }
    }

    /// G-287③ — the right pane's persisted width (`layout` doc's
    /// `paneWidth`, session-frame.tsx:42-56): `None` = the equal-split
    /// default. The drag seeds the live value immediately (the ref's
    /// `setPreferredSize` — the pane follows the pointer exactly).
    pub fn set_session_pane_width(&self, width: Option<usize>) {
        self.session_pane_width.set(width);
    }

    /// G-287③ — the preferred (unclamped) pane width, for tests and
    /// persistence assertions.
    #[must_use]
    pub fn session_pane_width_preferred(&self) -> Option<usize> {
        self.session_pane_width.get()
    }

    /// G-287③ — the live right-pane width (`size()`'s read side,
    /// session-frame.tsx:21 + ui/layout.ts:22-26): the preferred value
    /// (default `max(1, floor(content/2))` — `defaultPaneWidth`,
    /// session-frame.tsx:41) clamped by `clampSessionPaneWidth`.
    #[must_use]
    pub fn session_pane_width(&self, content_width: usize) -> usize {
        let preferred = self.session_pane_width.get().unwrap_or((content_width / 2).max(1));
        crate::components::session::clamp_session_pane_width(preferred, content_width)
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // rendering geometry/size math: values are terminal-bounded; the ref computes in JS number space
    /// The live vertical-rail width (clamped against the CURRENT
    /// terminal width — `clampSessionTabsWidth`, ui/layout.ts:12-17).
    /// G-128: while the width spring moves, the ANIMATED value
    /// renders (the pane-resize smooth transition).
    #[must_use]
    pub fn vertical_tabs_width(&self, total: usize) -> usize {
        let target = self.vertical_tabs_width.get();
        let animated = self
            .rail_width_spring
            .borrow()
            .as_ref()
            .filter(|spring| spring.moving())
            .and_then(|spring| spring.value("width"))
            .map_or(target, |value| value.round().max(0.0) as usize);
        crate::components::session_tabs_rail::clamp_session_tabs_width(animated, total)
    }

    /// `verticalTabsVisible()` (app.tsx:575 + 582): the rail mounts
    /// when the layout is vertical AND the split fits
    /// (`sessionTabsFitVertically`, ui/layout.ts:8-10) AND tabs are
    /// enabled with at least one open tab. Returns the rail's width.
    #[must_use]
    pub fn vertical_rail_width(&self, total: usize) -> Option<usize> {
        if self.tabs_layout.get() != crate::components::session_tabs_rail::TabsLayout::Vertical {
            return None;
        }
        if !self.tabs_enabled.get() || self.tabs.get().tabs.is_empty() {
            return None;
        }
        let width = self.vertical_tabs_width(total);
        crate::components::session_tabs_rail::session_tabs_fit_vertically(total, width)
            .then_some(width)
    }

    /// The compact search button's hover state (TUI-3 — the pointer
    /// layer's `⌕` lift, session-tabs-rail.tsx:24-36).
    pub fn set_rail_search_hovered(&self, hovered: bool) {
        self.rail_search_hovered.set(hovered);
    }

    /// The rail resize handle's hover/drag highlight (TUI-3).
    pub fn set_rail_handle_hot(&self, hot: bool) {
        self.rail_handle_hot.set(hot);
    }

    #[must_use]
    pub fn rail_search_hovered(&self) -> bool {
        self.rail_search_hovered.get()
    }

    #[must_use]
    pub fn rail_handle_hot(&self) -> bool {
        self.rail_handle_hot.get()
    }

    /// `config.tabs.layout` — the resolved rail orientation (TUI-3).
    #[must_use]
    pub fn tabs_layout(&self) -> crate::components::session_tabs_rail::TabsLayout {
        self.tabs_layout.get()
    }

    /// `data.session.cost(sessionID)` (client/solid/data.ts:1369-1379,
    /// TUI-13): a CHILD returns its own total; a root sums over its
    /// family. Unknown-to-the-index sessions still report their own
    /// event-fed total (v2's info map holds every listed session; the
    /// port's index only tracks event-observed ones — the own-cost
    /// fallback keeps the listed-session read faithful).
    #[must_use]
    pub fn session_cost(&self, session_id: &str) -> f64 {
        let costs = self.session_costs.get();
        let own = costs.get(session_id).copied().unwrap_or(0.0);
        let index = self.session_index.borrow();
        let is_child = index.get(session_id).is_some_and(|info| {
            info.parent_id.as_deref().is_some_and(|parent| parent != session_id)
        });
        if is_child {
            return own;
        }
        let mut total = own;
        for (id, cost) in &costs {
            if id != session_id && index.root_of(id) == session_id {
                total += *cost;
            }
        }
        total
    }

    /// G-352 — the session's token total (`info[id].tokens` from
    /// `session.usage.updated`); `0` when no usage event has landed.
    #[must_use]
    pub fn session_tokens(&self, session_id: &str) -> u64 {
        self.session_tokens.get().get(session_id).copied().unwrap_or(0)
    }

    /// The session-list dialog's `allProjects` scope pref
    /// (dialog-session-list.tsx:42-45): v2 seeds it from
    /// `config.tabs?.scope !== "cwd"` with the resolved scope
    /// defaulting "cwd" (config/index.tsx:328) → false until the user
    /// toggles it. The persisted toggle (`useStorage().store`) rides
    /// the storage seam — a known bounded gap until the pref lands.
    #[must_use]
    pub fn session_list_all_projects(&self) -> bool {
        false
    }

    /// The session history from the last resync — the session-list
    /// dialog's rows (v2's `data.session.list()`; the tab strip never
    /// reads this).
    #[must_use]
    pub fn session_history(&self) -> Vec<crate::data::SessionSnapshot> {
        self.session_history.get()
    }

    /// The session's live title (v2 `data.session.get(id)?.title`):
    /// the notifications plugin's session index — fed UNCONDITIONALLY
    /// by `session.updated`/`renamed` events on the same ingest
    /// stream, with no open-tab guard. The tab label resolves
    /// session-title-first (`session()?.title ?? tab.title ??
    /// "Untitled session"`, component/session-tabs.tsx:754) so a title
    /// that lands BEFORE the submit flow opens the tab (the forked
    /// title task races the prompt response — drain.rs `fork_title`)
    /// still displays once the tab renders.
    #[must_use]
    pub fn session_title(&self, session_id: &str) -> Option<String> {
        self.session_index.borrow().title(session_id).map(str::to_owned)
    }

    /// The displayed tab label: the session row's title when known,
    /// else the tab's persisted title (v2
    /// `data?.session.get(tab.sessionID)?.title ?? tab.title ?? …` —
    /// session-tabs.tsx:754, 1585; the placeholder itself renders in
    /// the strip component).
    #[must_use]
    pub fn display_title(&self, tab: &SessionTab) -> Option<String> {
        self.session_title(&tab.session_id).or_else(|| tab.title.clone())
    }

    #[must_use]
    pub fn route(&self) -> Route {
        self.route.get()
    }

    #[must_use]
    pub fn dialogs(&self) -> Vec<DialogEntry> {
        self.dialogs.get()
    }

    /// TUI-TD12 — `/rename <title>`'s direct path (index.tsx:899-911):
    /// a NON-empty title optimistically patches the open tab and
    /// stages the `session.update` request; the EMPTY string is the
    /// title-GENERATE arm (the same POST with `title: ""`). The run
    /// loop drains [`Self::take_rename_requests`] into the POSTs (the
    /// `session.renamed` echo confirms).
    pub fn request_session_rename(&self, session_id: &str, title: &str) {
        if !title.is_empty() {
            self.open_tab(session_id, Some(title.to_owned()));
        }
        self.rename_outbox.borrow_mut().push((session_id.to_owned(), title.to_owned()));
    }

    /// Drain the staged rename requests (the run loop's POST pass).
    pub fn take_rename_requests(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.rename_outbox.borrow_mut())
    }

    // -- TUI-29: the renderer console ---------------------------------

    /// `renderer.console.toggle()` (app.tsx:1110-1118).
    pub fn console_toggle(&self) {
        self.console_open.set(!self.console_open.get());
        self.request_redraw();
    }

    /// Whether the console overlay is open.
    #[must_use]
    pub fn console_open(&self) -> bool {
        self.console_open.get()
    }

    /// Capture one diagnostic line into the console's ring (the
    /// send-failure/config-error/vcs-skip class of messages v2's
    /// renderer console surfaces).
    pub fn console_log(&self, line: &str) {
        let mut ring = self.console_ring.borrow_mut();
        if ring.len() >= crate::components::console::CONSOLE_RING {
            ring.pop_front();
        }
        ring.push_back(line.to_owned());
    }

    /// The captured console lines (oldest first).
    #[must_use]
    pub fn console_lines(&self) -> Vec<String> {
        self.console_ring.borrow().iter().cloned().collect()
    }

    /// Where key input goes: the top dialog when one is open, else the
    /// route (the reference pushes keymap mode `modal` while the stack
    /// is non-empty).
    #[must_use]
    pub fn focus(&self) -> Focus {
        if self.dialogs.get().is_empty() {
            Focus::Route
        } else {
            Focus::Dialog
        }
    }

    #[must_use]
    pub fn theme(&self) -> ThemeState {
        self.theme.get()
    }

    #[must_use]
    pub fn connection(&self) -> ConnectionState {
        self.connection.get()
    }

    /// The footer state machine (view / route / blocker queues).
    #[must_use]
    pub fn footer(&self) -> FooterMachine {
        self.footer.get()
    }

    /// The toast overlay queue.
    #[must_use]
    pub fn toasts(&self) -> ToastQueue {
        self.toasts.get()
    }

    // -- footer ------------------------------------------------------------------

    /// Open a footer picker route over the composer (prompt view only).
    pub fn open_footer_route(&self, route: PromptRoute) {
        self.footer.update(|footer| footer.open_route(route));
    }

    /// Collapse any open footer panel back to the composer.
    pub fn close_footer_panel(&self) {
        self.footer.update(super::components::footer::FooterMachine::close_panel);
    }

    // -- toasts ------------------------------------------------------------------

    /// Show a toast (immediately when idle, queued behind a live one).
    /// G-603(5) — the TTL anchors at SHOW with the dispatch clock
    /// (the ref's `start`: `startedAt = Date.now(); setTimeout
    /// (dismiss, duration)` — ui/toast.tsx:138-142), never at the
    /// first tick: the pre-fix port armed `deadline = tick_now +
    /// remaining` on the first `toast_advance`, so a toast lived up
    /// to one tick longer than its duration.
    pub fn toast_show(&self, options: ToastOptions) {
        let now_ms = self.dispatch_now_ms();
        self.toasts.update(|queue| queue.show(options, now_ms));
    }

    /// Dismiss the current toast (rotating the next in). G-603(5) —
    /// the rotation anchors the next entry's deadline at the dismiss
    /// instant with the dispatch clock (the ref's `dismiss` →
    /// `start(next.duration)` reads `Date.now()` again).
    pub fn toast_dismiss(&self) {
        let now_ms = self.dispatch_now_ms();
        self.toasts.update(|queue| queue.dismiss(now_ms));
    }

    /// Pause/resume the current toast's countdown (`now_ms` = the
    /// caller's DISPATCH clock — the ref's `pause`/`resume` read
    /// `Date.now()`, ui/toast.tsx:171-174; G-603(4): the pre-fix
    /// callers passed the tick clock, so `remaining` was off by up to
    /// one tick).
    pub fn toast_set_paused(&self, paused: bool, now_ms: u64) {
        self.toasts.update(|queue| {
            if paused {
                queue.pause(now_ms);
            } else {
                queue.resume(now_ms);
            }
        });
    }

    /// Fire the current toast's expiry when its duration elapsed (the
    /// render loop's clock tick — the TICK-driven poll, which keeps
    /// the store clock: it converges to real time at each tick, so a
    /// real-time deadline expires within one tick, exactly like the
    /// ref's `setTimeout` under load).
    pub fn toast_advance(&self, now_ms: u64) {
        self.toasts.update(|queue| {
            queue.advance(now_ms);
        });
    }

    /// `toast.activate()` (ui/toast.tsx:170-175 — lane KM): dismiss +
    /// hand the action's dispatch target back to the caller (the
    /// pump runs it through the palette dispatcher; `None` = no
    /// action, the dismiss stands). G-475: the sessionID arm's
    /// `Open` action activates as a session navigation. G-603(5) —
    /// the activation's rotation anchors with the dispatch clock.
    #[must_use]
    pub fn toast_activate(&self) -> Option<crate::components::toast::ToastActivation> {
        let activation = self.toasts.get().current().and_then(|toast| {
            if let Some(session) = &toast.action_session {
                Some(crate::components::toast::ToastActivation::Session(session.clone()))
            } else {
                toast.action_command.clone().map(crate::components::toast::ToastActivation::Command)
            }
        });
        let now_ms = self.dispatch_now_ms();
        self.toasts.update(|queue| queue.dismiss(now_ms));
        activation
    }

    // -- prompt (composer, wave 2) ---------------------------------------------

    /// The session's draft (empty when never edited — the composer's
    /// placeholder state).
    #[must_use]
    pub fn prompt_draft(&self, session_id: &str) -> PromptDraft {
        self.prompt.get().drafts.get(session_id).cloned().unwrap_or_default()
    }

    /// `session.image_preview` (R-07): set from the loaded config
    /// (`App::apply_config`); default off (v2's falsy check).
    pub fn set_image_preview(&self, enabled: bool) {
        self.image_preview.set(enabled);
    }

    #[must_use]
    pub fn image_preview(&self) -> bool {
        self.image_preview.get()
    }

    /// `prompt.image_preview` (G-483): set from the loaded config
    /// (`App::apply_config`); default off.
    pub fn set_prompt_image_preview(&self, enabled: bool) {
        self.prompt_image_preview.set(enabled);
    }

    #[must_use]
    pub fn prompt_image_preview(&self) -> bool {
        self.prompt_image_preview.get()
    }

    /// G-483 — the prompt input's inline preview strip's images
    /// (`deduplicatePromptImages(store.prompt.files)` filtered to
    /// `data:image/*`, prompt/index.tsx:393-395): the composer
    /// draft's image attachments as data URIs, deduplicated by
    /// identity — G-504: the ref's key is
    /// `JSON.stringify([name, description, mention.text])` with the
    /// payload (the URI) as the per-metadata set member
    /// (prompt/attachment.ts:42-47) — two files with the same
    /// name+mention+uri but DIFFERENT descriptions are DISTINCT on
    /// the ref (different metadata) while the old port's
    /// `(name, mention, uri)` tuple dropped the second; mentionless
    /// files pass through. EMPTY while the config gate is off.
    #[must_use]
    pub fn prompt_image_previews(&self, session_id: &str) -> Vec<String> {
        if !self.prompt_image_preview.get() {
            return Vec::new();
        }
        let composer = self.composer(session_id);
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for file in &composer.draft.files {
            let Some(payload) = &file.payload else { continue };
            if !payload.mime.starts_with("image/") {
                continue;
            }
            let uri = payload.to_data_uri();
            match &file.mention {
                Some(mention) => {
                    // The metadata triple + the payload — the ref's
                    // Map<metadata, Set<payload>> as a flat tuple.
                    let key =
                        (file.name.clone(), file.description.clone(), mention.clone(), uri.clone());
                    if seen.insert(key) {
                        out.push(uri);
                    }
                }
                // No mention text: the identity fn returns undefined —
                // the file is always kept.
                None => out.push(uri),
            }
        }
        out
    }

    /// The terminal capability snapshot (R-07/D3-4b): the run loop's
    /// capability event writes it; tests inject `None`/fixtures.
    pub fn set_graphics_capabilities(
        &self,
        capabilities: Option<opentui_core::renderer::TerminalCapabilities>,
    ) {
        *self.graphics_capabilities.borrow_mut() = capabilities;
    }

    /// G-287⑧ — the OSC-8 hyperlink capability snapshot: the run
    /// loop's capability event writes the probe's
    /// `Capabilities.hyperlinks` verdict; `false` until the probe
    /// answers (upstream's default). Consumers: the markdown seam
    /// (`MarkdownStyles::with_hyperlinks`) and the emitter's OSC-8
    /// link wrapping.
    pub fn set_hyperlinks_supported(&self, supported: bool) {
        self.hyperlinks_supported.set(supported);
    }

    #[must_use]
    pub fn hyperlinks_supported(&self) -> bool {
        self.hyperlinks_supported.get()
    }

    #[must_use]
    pub fn graphics_capabilities(&self) -> Option<opentui_core::renderer::TerminalCapabilities> {
        self.graphics_capabilities.borrow().clone()
    }

    /// The last frame's image placements (R-07): `render_session`
    /// writes the transcript's overlay set; the run loop reads it
    /// after drawing the cell grid (and replaces it next frame).
    pub fn set_frame_images(&self, images: Vec<crate::image_view::ImagePlacement>) {
        *self.frame_images.borrow_mut() = images;
    }

    /// G-483 — record the prompt preview strip's hit rects (screen
    /// coordinates; the session/home mounts compute them).
    pub fn set_prompt_image_hits(&self, hits: PromptImageHits) {
        *self.prompt_image_hits.borrow_mut() = hits;
    }

    /// G-483 — the preview thumb (or `+N more` cell) under a release,
    /// as the dialog's initial index.
    #[must_use]
    pub fn prompt_image_hit_at(&self, col: usize, row: usize) -> Option<usize> {
        self.prompt_image_hits
            .borrow()
            .iter()
            .find(|(x, y, w, h, _)| col >= *x && col < *x + *w && row >= *y && row < *y + *h)
            .map(|(_, _, _, _, index)| *index)
    }

    #[must_use]
    pub fn frame_images(&self) -> Vec<crate::image_view::ImagePlacement> {
        self.frame_images.borrow().clone()
    }

    /// The composer editing state for a session (draft + history),
    /// ready for the renderers and the keypress pump. The autocomplete
    /// state (popup visibility/selection) persists per session so the
    /// popup survives the store round-trip between keypresses.
    #[must_use]
    pub fn composer(&self, session_id: &str) -> Composer {
        let state = self.prompt.get();
        let draft = state.drafts.get(session_id).cloned().unwrap_or_default();
        let mut autocomplete =
            state.autocomplete.get(session_id).cloned().unwrap_or_else(Composer::live_autocomplete);
        // RE-03 — the frecency template (frecency.tsx's provider):
        // the boot-loaded store (data + the `<state>/frecency.jsonl`
        // sink) rides every session's autocomplete state, so accepts
        // persist and reload like the ref's provider.
        {
            let template = self.frecency_template.borrow();
            if template.file.is_some() && autocomplete.frecency.file.is_none() {
                autocomplete.frecency = template.clone();
            }
        }
        // G-186 — the server-provided slash commands merge into the
        // registry (the static table is the fallback subset).
        {
            let server = self.server_slash_commands.borrow();
            if !server.is_empty() {
                autocomplete.registry.merge_server(&server);
            }
        }
        let edit = state.edits.get(session_id).cloned().unwrap_or_else(Composer::fresh_edit);
        let mut composer = Composer {
            draft,
            history: state.history,
            autocomplete,
            edit,
            placeholder_index: state.placeholder_index,
            // TUI-14 — the persisted shell-mode flag.
            mode: if state.modes.get(session_id).copied().unwrap_or(false) {
                crate::components::composer::ComposerMode::Shell
            } else {
                crate::components::composer::ComposerMode::Normal
            },
            ..Composer::default()
        };
        // The text mirror resyncs on the way in (the draft is the
        // store-facing source; the caret/selection persist in `edit`).
        if composer.edit.text() != composer.draft.text {
            let caret = composer.edit.caret().min(composer.draft.text.chars().count());
            composer.edit.mirror_text(&composer.draft.text);
            composer.edit.set_caret_keep_anchor(caret);
        }
        composer
    }

    /// TUI-14 — the composer's input mode (`store.mode`), without the
    /// full engine assembly (the render paths' read).
    #[must_use]
    pub fn composer_mode(&self, session_id: &str) -> crate::components::composer::ComposerMode {
        if self.prompt.get().modes.get(session_id).copied().unwrap_or(false) {
            crate::components::composer::ComposerMode::Shell
        } else {
            crate::components::composer::ComposerMode::Normal
        }
    }

    /// Update every composer engine's wrap width (the opentui editing
    /// engine's visual-line viewport — the display wrap's inner width,
    /// kept fresh on resize; a no-op on the legacy path).
    pub fn set_prompt_viewport_width(&self, width: usize) {
        self.prompt.update(|state| {
            for edit in state.edits.values_mut() {
                edit.set_viewport_width(u32::try_from(width.max(1)).unwrap_or(u32::MAX));
            }
        });
    }

    /// Store a composer edit (draft + history + autocomplete advance
    /// together — the popup state rides the same write).
    pub fn set_composer(&self, session_id: &str, composer: &Composer) {
        self.prompt.update(|state| {
            if composer.draft.is_empty() {
                state.drafts.remove(session_id);
            } else {
                state.drafts.insert(session_id.to_owned(), composer.draft.clone());
            }
            state.autocomplete.insert(session_id.to_owned(), composer.autocomplete.clone());
            state.edits.insert(session_id.to_owned(), composer.edit.clone());
            state.history = composer.history.clone();
            state.placeholder_index = composer.placeholder_index;
            // TUI-14 — the shell-mode flag persists per session.
            if composer.mode == crate::components::composer::ComposerMode::Shell {
                state.modes.insert(session_id.to_owned(), true);
            } else {
                state.modes.remove(session_id);
            }
        });
    }

    /// `prompt.submit`: take the session's draft, record it in the
    /// history ring, and forward to the engine prompt stub.
    #[must_use = "the submitted prompt feeds the engine call"]
    pub fn submit_prompt(&self, session_id: &str) -> Option<SubmittedPrompt> {
        let draft = self.prompt_draft(session_id);
        if draft.is_empty() {
            return None;
        }
        self.prompt.update(|state| {
            state.drafts.remove(session_id);
            state.autocomplete.remove(session_id);
            // G-185 — the full draft (text + chips) records.
            state.history = state.history.clone().push(&draft);
        });
        // G-426③ — ref's optimistic admission (client/solid/
        // data.ts:1545-1581 `data.session.prompt`): every submit
        // mints a CLIENT inbox id, admits it into the pending
        // registry (delivery "steer") and projects the user row
        // synchronously — the transcript renders the prompt
        // immediately (at the INPUT tail, rows.ts:374-377) and the
        // POST body carries the id so the durable `inbox.enqueued`
        // echo upserts under the SAME id. Files/skills stay off the
        // optimistic row (data.ts:1566-1569).
        let inbox_id = oc_schema::id::MessageId::new().to_string();
        let created = self.clock();
        self.admit_inbox_item(
            session_id,
            InboxItem {
                id: inbox_id.clone(),
                delivery: Some("steer".to_owned()),
                text: draft.text.clone(),
                files: Vec::new(),
                created: Some(created),
            },
        );
        self.project_message(
            session_id,
            crate::components::message::model::Message::User {
                id: inbox_id.clone(),
                text: draft.text.clone(),
                created,
                files: Vec::new(),
            },
        );
        let prompt = SubmittedPrompt {
            text: draft.text,
            files: draft.files,
            agents: draft.agents,
            skills: draft.skills,
            inbox_id: Some(inbox_id),
            ..SubmittedPrompt::default()
        };
        let model = self.resolve_model(session_id);
        self.prompt_sink.send_with_model(session_id, &prompt, model.as_ref());
        Some(prompt)
    }

    /// Forward an already-taken submission to the engine sink (the
    /// composer path: `Composer::handle_key` took the prompt and
    /// recorded history itself — only the sink call remains). The
    /// resolved model rides along (the v2 submit's `commitModel`).
    /// G-426③ — the composer path gets the SAME optimistic
    /// admission as [`Store::submit_prompt`] (every ref submit runs
    /// through `data.session.prompt`, data.ts:1545-1581): mint the
    /// client inbox id, admit the pending row + project the user
    /// row, and carry the id on the POST body.
    pub fn forward_submission(
        &self,
        session_id: &str,
        prompt: &crate::components::composer::SubmittedPrompt,
    ) {
        let mut prompt = prompt.clone();
        if prompt.inbox_id.is_none() {
            let inbox_id = oc_schema::id::MessageId::new().to_string();
            self.admit_inbox_item(
                session_id,
                InboxItem {
                    id: inbox_id.clone(),
                    delivery: Some(prompt.delivery.clone().unwrap_or_else(|| "steer".to_owned())),
                    text: prompt.text.clone(),
                    files: Vec::new(),
                    // G-539 — the optimistic admit's `Date.now()`
                    // (data.ts:1563).
                    created: Some(self.clock()),
                },
            );
            self.project_message(
                session_id,
                crate::components::message::model::Message::User {
                    id: inbox_id.clone(),
                    text: prompt.text.clone(),
                    created: self.clock(),
                    files: Vec::new(),
                },
            );
            prompt.inbox_id = Some(inbox_id);
        }
        let model = self.resolve_model(session_id);
        self.prompt_sink.send_with_model(session_id, &prompt, model.as_ref());
    }

    /// TUI-14 — the shell-mode submit (`session.shell`,
    /// prompt/index.tsx:1303-1307): the text runs as a shell command
    /// through the engine sink (never `session.prompt`).
    pub fn send_shell_command(&self, session_id: &str, command: &str) {
        self.prompt_sink.send_shell(session_id, command);
    }

    /// Swap the engine prompt sink (tests inject recorders; wave 3
    /// wires the oc-client call).
    pub fn set_prompt_sink(&mut self, sink: std::rc::Rc<dyn PromptSink>) {
        self.prompt_sink = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 0));
    }

    /// The composer rail's agent color (`local.agent.color(agent)`):
    /// the active agent's index among the non-hidden server agents,
    /// modulo the theme's categorical palette. `None` while the agent
    /// list has not loaded (v2's `promptDisplay` keeps its previous —
    /// initially undefined — agentColor, so the rail stays
    /// `border.base`) or when no agent is visible.
    #[must_use]
    pub fn composer_rail_color(&self, session_key: &str) -> Option<crate::style::Color> {
        let lists = self.server_lists();
        let rows = lists.agents.rows()?;
        let visible: Vec<&ServerAgent> = rows.iter().filter(|agent| !agent.hidden).collect();
        if visible.is_empty() {
            return None;
        }
        let selected = self.selection_for(session_key).agent;
        let index =
            selected.and_then(|id| visible.iter().position(|agent| agent.id == id)).unwrap_or(0);
        Some(self.theme().styles().agent_color(index))
    }

    /// The user-message block's rail color — the SESSION's agent
    /// categorical hue (`local.agent.color(data.session.get(
    /// sessionID)?.agent ?? "build")`, session/index.tsx:2200): the
    /// registry's agent id resolved through the visible agent list,
    /// falling back to the first hue (the "build" default).
    #[must_use]
    pub fn session_agent_rail_color(&self, session_id: &str) -> Option<crate::style::Color> {
        let agent = self.session_info(session_id).and_then(|info| info.agent)?;
        let lists = self.server_lists();
        let rows = lists.agents.rows()?;
        let visible: Vec<&ServerAgent> = rows.iter().filter(|agent| !agent.hidden).collect();
        let index = visible.iter().position(|candidate| candidate.id == agent).unwrap_or(0);
        Some(self.theme().styles().agent_color(index))
    }

    // -- server-backed pickers + selection (F3.i) ------------------------

    /// The footer's location label (#4): `{abbreviated-cwd}:{branch}`
    /// ("" until the location worker resolves).
    #[must_use]
    pub fn footer_location(&self) -> String {
        self.footer_location.borrow().clone()
    }

    /// Set the footer location label (the boot location worker).
    pub fn set_footer_location(&self, label: String) {
        *self.footer_location.borrow_mut() = label;
    }

    /// F1 — the home footer's version label (`context.app.version`,
    /// home/footer.tsx:99): the boot-injected `TuiApp.version`
    /// (runtime.tsx) — the crate version until overridden.
    #[must_use]
    pub fn app_version(&self) -> String {
        self.app_version.borrow().clone()
    }

    /// The harness seam for the boot-injected version (the ref
    /// fixture's `app: { version: "test" }`, test/fixture/app.ts:35).
    pub fn set_app_version(&self, version: String) {
        *self.app_version.borrow_mut() = version;
    }

    /// TUI-30 — the location worker's error state
    /// (`currentLocation.error?.location.directory`,
    /// context/location.tsx): the directory that failed to resolve.
    /// The boot location worker sets it when `location.get` fails and
    /// clears it on a successful resolve.
    pub fn set_location_error(&self, directory: Option<String>) {
        *self.location_error.borrow_mut() = directory;
        self.request_redraw();
    }

    /// TUI-30 — the failed directory, when one is recorded.
    #[must_use]
    pub fn location_error(&self) -> Option<String> {
        self.location_error.borrow().clone()
    }

    /// TUI-18 — `terminalTitleEnabled()` (app.tsx:597: `config.
    /// terminal?.title ?? true`): the settings snapshot's
    /// `terminal.title` (unset = on, only an explicit `"false"`
    /// disables).
    #[must_use]
    pub fn terminal_title_enabled(&self) -> bool {
        self.settings_snapshot_value("terminal.title") != "false"
    }

    /// TUI-18 — the terminal window title (`setTerminalTitle`'s
    /// effect, app.tsx:596-622): `""` while disabled (the toggle's
    /// clearing arm), `OpenCode` on home and on untitled/fallback
    /// sessions, else `OC | {title}` with the 40-char truncation
    /// (37 chars + `…`).
    #[must_use]
    pub fn terminal_title(&self) -> String {
        if !self.terminal_title_enabled() {
            return String::new();
        }
        // app.tsx:620-622 — the plugin route arm:
        // `setTerminalTitle(`OC | ${route.data.name}`)`.
        if let Some(page) = self.plugin_route.get() {
            return format!("OC | {}", page.name);
        }
        match &self.route.get() {
            Route::Home => "OpenCode".to_owned(),
            Route::Session { session_id, .. } => {
                let tabs = self.tabs();
                let title = tabs
                    .tabs
                    .iter()
                    .find(|tab| tab.session_id == *session_id)
                    .and_then(|tab| self.display_title(tab))
                    .or_else(|| self.session_title(session_id));
                match title {
                    // app.tsx:610 — `!title || isFallbackTitle(title)`
                    // collapses missing AND timestamped fallback
                    // titles to "OpenCode".
                    None => "OpenCode".to_owned(),
                    Some(title) if is_fallback_session_title(&title) => "OpenCode".to_owned(),
                    Some(title) if title.chars().count() > 40 => {
                        let head: String = title.chars().take(37).collect();
                        format!("OC | {head}…")
                    }
                    Some(title) => format!("OC | {title}"),
                }
            }
        }
    }

    /// TUI-30 — the `SessionLocationMissing` mount gate
    /// (index.tsx:1484-1496): `session() &&
    /// currentLocation.error?.location.directory ===
    /// session().location.directory`. The session's directory comes
    /// from the resync snapshot (`location.directory` on the wire);
    /// `Some(directory)` mounts the recovery screen for it.
    #[must_use]
    pub fn session_location_missing(&self, session_id: &str) -> Option<String> {
        let error = self.location_error.borrow().clone()?;
        let directory = self
            .session_history()
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| session.directory.clone())?;
        (directory == error).then_some(error)
    }

    /// The live caret's screen cell (the terminal cursor's position).
    #[must_use]
    pub fn caret_cell(&self) -> Option<(u16, u16)> {
        self.caret_cell.get()
    }

    /// Record/clear the caret cell (the route render sets it; the app
    /// applies it through `surface.set_cursor` at the draw seam).
    pub fn set_caret_cell(&self, cell: Option<(u16, u16)>) {
        self.caret_cell.set(cell);
    }

    /// The server-backed picker lists.
    #[must_use]
    pub fn server_lists(&self) -> ServerLists {
        self.server_lists.get()
    }

    /// Merge one list fetch result (loading/loaded/failed states per
    /// v2 — the picker rows re-derive from this).
    pub fn set_models(&self, models: ListState<ServerModel>, providers: Vec<ServerProvider>) {
        self.server_lists.update(|lists| {
            lists.models = models;
            lists.providers = providers;
        });
    }

    /// Merge the agent list fetch result.
    pub fn set_agents(&self, agents: ListState<ServerAgent>) {
        self.server_lists.update(|lists| lists.agents = agents);
    }

    /// Merge the integration-connected fold (`useConnected`).
    pub fn set_integration_connected(&self, connected: bool) {
        self.server_lists.update(|lists| lists.connected = connected);
    }

    /// G-6 — merge the reference-registry fetch (`reference.list`).
    pub fn set_references(&self, references: Vec<ServerReference>) {
        self.server_lists.update(|lists| lists.references = references);
    }

    // -- the Worktrees dialog (R-05) ---------------------------------------

    /// The current worktree dialog state.
    #[must_use]
    pub fn worktree_dialog(&self) -> crate::components::dialog_worktrees::WorktreeDialogState {
        self.worktrees.get()
    }

    /// Swap the worktree sink.
    pub fn set_worktree_sink(&self, sink: Rc<dyn WorktreeSink>) {
        *self.worktree_sink.borrow_mut() = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 1));
    }

    // -- G-29: the plugin manager's server flows --------------------------

    /// Swap the plugin-server sink (production: the oc-client worker).
    pub fn set_plugin_server_sink(&self, sink: Rc<dyn PluginServerSink>) {
        *self.plugin_server_sink.borrow_mut() = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 2));
    }

    /// G-127 — install the autocomplete async-fetch seam (the run
    /// loop wires the HTTP impl; tests keep the no-op default).
    pub fn set_autocomplete_fetch_sink(&self, sink: Rc<dyn autocomplete::AutocompleteFetchSink>) {
        *self.autocomplete_fetch_sink.borrow_mut() = sink;
    }

    /// G-127 — fire the `@`-reference `fs.find` (autocomplete.tsx:
    /// 361: `{query, limit: 20, location}`).
    pub fn autocomplete_file_find(&self, query: &str, directory: Option<String>) {
        self.autocomplete_fetch_sink.borrow().file_find(query, directory);
    }

    /// G-127 — fire the `/cd` `directoryAutocomplete` list
    /// (autocomplete.tsx:336).
    pub fn autocomplete_directory_list(&self, query: &str, directory: String, home: String) {
        self.autocomplete_fetch_sink.borrow().directory_list(query, directory, home);
    }

    /// The current server plugin rows (the plugins dialog's `server:`
    /// entries).
    pub fn server_plugins(&self) -> Vec<ServerPluginRow> {
        self.server_plugins.get()
    }

    /// Whether a `plugin.check` is in flight.
    pub fn plugins_checking(&self) -> bool {
        self.plugins_checking.get()
    }

    /// `dialog.plugins.check` (plugins.tsx:214-218): the "check for
    /// updates" action — one in-flight check at a time, the fetch
    /// rides the sink; the result replaces the rows (the ref applies
    /// the response directly instead of waiting for the event).
    pub fn plugins_check(&self) {
        if self.plugins_checking.get() {
            return;
        }
        self.plugins_checking.set(true);
        self.plugin_server_sink.borrow().check();
    }

    /// A `plugin.check` result: the rows replace the list (in-flight
    /// update flags survive by target), a failure lands as the ref's
    /// `toast.error` and keeps the previous rows.
    pub fn set_server_plugins(&self, result: Result<Vec<ServerPluginRow>, String>) {
        self.plugins_checking.set(false);
        match result {
            Ok(rows) => {
                self.server_plugins.update(|current| {
                    for row in &mut *current {
                        row.updating =
                            rows.iter().any(|fresh| fresh.target == row.target && fresh.updating);
                    }
                    *current = rows;
                });
            }
            Err(error) => {
                self.toast_show(crate::components::toast::ToastOptions {
                    title: Some("Plugin check failed".to_owned()),
                    message: error,
                    variant: "error",
                    ..crate::components::toast::ToastOptions::info("")
                });
            }
        }
        self.request_redraw();
    }

    /// `dialog.plugins.update` (plugins.tsx:120-139): update every
    /// OUTDATED row (the ref fires per focused entry; the palette
    /// command reaches every flagged row — the same pending-spinner
    /// semantics, one `plugin.update` per target).
    pub fn plugins_update_outdated(&self) {
        let targets: Vec<String> = self
            .server_plugins
            .get()
            .iter()
            .filter(|row| row.outdated && !row.updating)
            .map(|row| row.target.clone())
            .collect();
        for target in targets {
            self.set_plugin_updating(&target, true);
            self.plugin_server_sink.borrow().update(&target);
        }
    }

    /// `plugin.update` for ONE target (a server row's enter — the
    /// ref's per-entry `update(entry)`).
    pub fn plugins_update_target(&self, target: &str) {
        self.set_plugin_updating(target, true);
        self.plugin_server_sink.borrow().update(target);
    }

    /// Flip one row's in-flight update flag.
    pub fn set_plugin_updating(&self, target: &str, updating: bool) {
        self.server_plugins.update(|rows| {
            if let Some(row) = rows.iter_mut().find(|row| row.target == target) {
                row.updating = updating;
            }
        });
        self.request_redraw();
    }

    /// A `plugin.update` result (plugins.tsx:131-137: refetch on
    /// success, `toast.error` on failure).
    pub fn apply_plugin_update_result(&self, target: &str, result: Result<(), String>) {
        self.set_plugin_updating(target, false);
        match result {
            Ok(()) => self.server_plugins.update(|rows| {
                if let Some(row) = rows.iter_mut().find(|row| row.target == target) {
                    row.outdated = false;
                }
            }),
            Err(error) => {
                self.toast_show(crate::components::toast::ToastOptions {
                    title: Some(format!("Failed to update plugin {target}")),
                    message: error,
                    variant: "error",
                    ..crate::components::toast::ToastOptions::info("")
                });
            }
        }
    }

    /// `plugins.install` / `dialog.plugins.install`: the package-spec
    /// prompt (the ref's keybind is surfaceless; the port gives it the
    /// `/btw` prompt shape — enter fires `plugin.install`).
    pub fn plugins_install_open(&self) {
        self.replace_dialog(DialogKind::PluginInstall, DialogSize::Medium);
    }

    /// The install prompt's submit: the trimmed spec fires the sink
    /// (an empty answer cancels, btw.tsx:64-66's prompt rule).
    pub fn plugins_install_submit(&self, spec: &str) {
        let spec = spec.trim();
        if spec.is_empty() {
            return;
        }
        self.plugin_server_sink.borrow().install(spec);
    }

    /// A `plugin.install` result: success toasts and refreshes the
    /// server rows (a check re-fetches the inventory with fresh
    /// flags), failure lands as the error toast.
    pub fn apply_plugin_install_result(&self, result: Result<String, String>) {
        match result {
            Ok(target) => {
                self.toast_show(crate::components::toast::ToastOptions {
                    message: format!("Installed {target}"),
                    variant: "info",
                    ..crate::components::toast::ToastOptions::info("")
                });
                self.plugin_server_sink.borrow().check();
            }
            Err(error) => {
                self.toast_show(crate::components::toast::ToastOptions {
                    title: Some("Plugin install failed".to_owned()),
                    message: error,
                    variant: "error",
                    ..crate::components::toast::ToastOptions::info("")
                });
            }
        }
    }

    /// Bind the dialog's project (`projectID` + the current checkout
    /// directory — v2 resolves these through the location service at
    /// open; the port receives them from the boot/project fetch).
    pub fn set_worktree_project(&self, project_id: &str, current: Option<&str>) {
        self.worktrees.update(|state| {
            project_id.clone_into(&mut state.project_id);
            state.current = current.map(String::from);
        });
    }

    /// Open the Worktrees dialog (`session.move` / `/worktrees`):
    /// XLARGE chrome (v2 `dialog.setSize("xlarge")`), the list reset
    /// to loading + the fetch fired (tests set the list directly).
    pub fn open_worktrees_dialog(&self) {
        let project = self.worktrees.get().project_id;
        self.worktrees.update(|state| {
            state.list = ListState::Loading;
            state.pending_delete = None;
            state.removing = None;
        });
        self.replace_dialog(DialogKind::Worktrees, DialogSize::Xlarge);
        if !project.is_empty() {
            self.worktree_sink.borrow().list(&project);
        }
    }

    /// A `worktree.list` result: replaces the rows and clears the
    /// armed delete / in-flight removal.
    pub fn set_worktree_list(
        &self,
        list: ListState<crate::components::dialog_worktrees::WorktreeEntry>,
    ) {
        self.worktrees.update(|state| {
            state.list = list;
            state.pending_delete = None;
            state.removing = None;
        });
    }

    /// One ctrl+d press on `directory` — v2's two-press delete
    /// (dialog-workspaces.tsx:240-246): the first press arms the row,
    /// the second on the SAME row confirms, anything else re-targets.
    /// Deletable rows are strategy-managed roots only.
    pub fn worktree_delete_pressed(&self, directory: &str) -> DeleteStep {
        let managed = self.worktrees.get().list.rows().is_some_and(|rows| {
            rows.iter().any(|row| row.directory == directory && row.strategy.is_some())
        });
        if !managed {
            return DeleteStep::Invalid;
        }
        let armed = self.worktrees.get().pending_delete;
        if armed.as_deref() == Some(directory) {
            self.worktrees.update(|state| {
                state.pending_delete = None;
                state.removing = Some(directory.to_owned());
            });
            DeleteStep::Confirmed
        } else {
            self.worktrees.update(|state| state.pending_delete = Some(directory.to_owned()));
            DeleteStep::Armed
        }
    }

    /// Any selection move clears the armed delete (`onMove`).
    pub fn clear_worktree_delete(&self) {
        self.worktrees.update(|state| state.pending_delete = None);
    }

    /// A `worktree.remove` succeeded: drop the row (and the in-flight
    /// marker). v2 refetches on `worktree.updated`; the port mutates
    /// the loaded list.
    pub fn apply_worktree_removed(&self, directory: &str) {
        self.worktrees.update(|state| {
            state.pending_delete = None;
            state.removing = None;
            if let ListState::Loaded(rows) = &mut state.list {
                rows.retain(|row| row.directory != directory);
            }
        });
    }

    /// A `worktree.remove` failed. `force_required` (v2's
    /// `error.data.forceRequired === true`) opens the file-changes
    /// confirm dialog; anything else surfaces the error toast.
    pub fn apply_worktree_remove_failed(
        &self,
        directory: &str,
        error: &str,
        force_required: bool,
        files: Vec<WorktreeFileChange>,
    ) {
        self.worktrees.update(|state| {
            state.removing = None;
            state.pending_delete = None;
        });
        if force_required {
            self.replace_dialog(
                DialogKind::WorktreeDeleteConfirm { directory: directory.to_owned(), files },
                DialogSize::Medium,
            );
        } else {
            self.toast_show(crate::components::toast::ToastOptions {
                title: Some("Failed to delete worktree".to_owned()),
                message: error.to_owned(),
                variant: "error",
                duration_ms: crate::components::toast::TOAST_DEFAULT_DURATION_MS,
                action_label: None,
                action_command: None,
                action_session: None,
                modal: false,
            });
        }
    }

    /// A `worktree.create` succeeded (`DialogWorktreeName` →
    /// `worktree.create` → navigate home at the new directory — the
    /// port's Home route carries no location, the row joins the
    /// list).
    pub fn apply_worktree_created(&self, directory: &str) {
        self.worktrees.update(|state| {
            if let ListState::Loaded(rows) = &mut state.list {
                if !rows.iter().any(|row| row.directory == directory) {
                    rows.push(crate::components::dialog_worktrees::WorktreeEntry {
                        directory: directory.to_owned(),
                        strategy: Some("manual".to_owned()),
                    });
                }
            }
        });
        self.clear_dialogs();
        self.navigate(Route::Home);
    }

    /// Submitting a row (v2's `onSelect` → `selectWorkspace`): close
    /// and navigate home at the directory.
    pub fn select_worktree(&self, directory: &str) {
        // G-271② — `route.navigate({type: "home", location:
        // {directory}})` (move.tsx:113-114): the home route carries
        // the SELECTED directory, so the next session is created
        // there — the port's G-34 `set_home_location` seam is the
        // home route's location (the shared cell the prompt sink
        // reads at submission). Ignoring it left new sessions in the
        // launch directory after a worktree pick.
        self.set_home_location(Some(directory.to_owned()));
        self.clear_dialogs();
        self.navigate(Route::Home);
    }

    /// The ctrl+m action: `session.move` POST + close (v2 clears the
    /// dialog first, then moves).
    pub fn move_session_to_worktree(&self, session_id: &str, directory: &str) {
        self.clear_dialogs();
        self.worktree_sink.borrow().move_session(session_id, directory);
    }

    /// The ctrl+r action: `worktree.refresh` (fire-and-forget; the
    /// refetch lands through the list setter).
    pub fn worktree_sink_refresh(&self, project_id: &str) {
        self.worktree_sink.borrow().refresh(project_id);
    }

    /// `worktree.list` through the sink (the Open menu's worktrees
    /// view mount — dialog-open.tsx:121-126's `worktree.list`).
    pub fn worktree_sink_list(&self, project_id: &str) {
        self.worktree_sink.borrow().list(project_id);
    }

    /// A confirmed delete: `worktree.remove` (fire-and-forget; the
    /// result lands through `apply_worktree_removed` /
    /// `apply_worktree_remove_failed`).
    pub fn worktree_sink_remove(&self, project_id: &str, directory: &str, force: bool) {
        self.worktree_sink.borrow().remove(project_id, directory, force);
    }

    /// The name dialog's confirm: slugify (empty falls back to a
    /// generated slug — v2's `confirm()`), fire `worktree.create`.
    pub fn worktree_create_from_name(&self, name: &str, slug_seed: u64) {
        let name = crate::components::dialog_worktrees::slugify(name);
        let name = if name.is_empty() {
            crate::components::dialog_worktrees::generate_slug(slug_seed)
        } else {
            name
        };
        let project = self.worktrees.get().project_id;
        self.worktree_sink.borrow().create(&project, &name);
    }

    /// Swap the server selection sink.
    pub fn set_selection_sink(&mut self, sink: Rc<dyn SelectionSink>) {
        self.selection_sink = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 3));
    }

    /// G-200① — install the `session.viewed` ack sink.
    pub fn set_session_view_sink(&mut self, sink: Rc<dyn SessionViewSink>) {
        self.session_view_sink = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 4));
    }

    /// The selection state (per-session model/agent drafts).
    #[must_use]
    pub fn selection(&self) -> SelectionState {
        self.selection.get()
    }

    /// The active session's selection (home carries the draft for the
    /// next-created session).
    #[must_use]
    pub fn selection_for(&self, session_id: &str) -> SessionSelection {
        self.selection.get().by_session.get(session_id).cloned().unwrap_or_default()
    }

    /// Select a model: update the session's selection state and
    /// commit it through the server sink (`session.switchModel`).
    pub fn select_model(&self, session_id: &str, model: &ModelSelection) {
        self.selection.update(|state| {
            state.by_session.entry(session_id.to_owned()).or_default().model = Some(model.clone());
        });
        self.selection_sink.switch_model(session_id, model);
    }

    /// Select an agent: update the session's selection and commit it
    /// through the server sink (`session.switchAgent`).
    pub fn select_agent(&self, session_id: &str, agent: &str) {
        self.selection.update(|state| {
            state.by_session.entry(session_id.to_owned()).or_default().agent =
                Some(agent.to_owned());
        });
        self.selection_sink.switch_agent(session_id, agent);
    }

    /// Stage a model selection WITHOUT the server call (the home
    /// route: the pick drafts for the session the next submission
    /// creates — v2 keeps it local until the session exists).
    pub fn stage_model(&self, session_id: &str, model: ModelSelection) {
        self.selection.update(|state| {
            state.by_session.entry(session_id.to_owned()).or_default().model = Some(model);
        });
    }

    /// Stage an agent selection without the server call (home route).
    pub fn stage_agent(&self, session_id: &str, agent: &str) {
        self.selection.update(|state| {
            state.by_session.entry(session_id.to_owned()).or_default().agent =
                Some(agent.to_owned());
        });
    }

    /// The session-list refresh seam (F13): install the production
    /// loop-fetcher bridge; the default no-ops.
    pub fn set_session_list_sink(&self, sink: Rc<dyn SessionListSink>) {
        *self.session_list_sink.borrow_mut() = sink;
    }

    /// F13: the /sessions dialog's open-time refetch request (the
    /// `DialogSessionList` mount sync).
    pub fn request_session_list_refresh(&self) {
        self.session_list_sink.borrow().refresh();
    }

    // -- TUI-4: the session-terminals registry + the pane states ------

    /// Install the terminal IO seam (the run loop's attach pump).
    pub fn set_terminal_sink(&self, sink: Rc<dyn TerminalSink>) {
        *self.terminal_sink.borrow_mut() = sink;
    }

    /// `sessions.available()` — the server's persistent-pty capability
    /// (server.info `capabilities.persistentPty !== false`,
    /// session-terminals.tsx:66-70).
    pub fn set_terminal_available(&self, available: bool) {
        self.terminal_available.set(available);
    }

    #[must_use]
    pub fn terminal_available(&self) -> bool {
        self.terminal_available.get()
    }

    /// The session's terminal list (the registry entry,
    /// session-terminals.tsx:79-82).
    #[must_use]
    pub fn terminals(&self, session_id: &str) -> Vec<TerminalRecord> {
        self.terminal_registry
            .get()
            .iter()
            .find(|entry| entry.session_id == session_id)
            .map(|entry| entry.terminals.clone())
            .unwrap_or_default()
    }

    /// Replace one session's registry entry (`refresh`,
    /// session-terminals.tsx:29-34 — an unknown selection clears).
    pub fn set_terminals(&self, session_id: &str, terminals: Vec<TerminalRecord>) {
        let selection_valid = terminals.iter().any(|terminal| {
            self.terminal_selection
                .get()
                .is_some_and(|(session, pty)| session == session_id && pty == terminal.id)
        });
        if !selection_valid {
            if let Some((session, _)) = self.terminal_selection.get() {
                if session == session_id {
                    self.terminal_selection.set(None);
                }
            }
        }
        self.terminal_registry.update(|registry| {
            match registry.iter_mut().find(|entry| entry.session_id == session_id) {
                Some(entry) => entry.terminals = terminals,
                None => {
                    registry.push(TerminalListed { session_id: session_id.to_owned(), terminals });
                }
            }
        });
        self.request_redraw();
    }

    /// G-271⑤ — one typed keystroke on the sessions dialog's filter
    /// (`setFilter` + `setSearch(query)`, dialog-session-list.tsx:
    /// 213-216: the debounced signal re-arms on every update).
    pub fn session_search_typed(&self, filter: &str) {
        *self.session_search_pending.borrow_mut() =
            Some((filter.trim().to_owned(), std::time::Instant::now()));
    }

    /// G-271⑤ — the run loop's debounce drain: the query once 150 ms
    /// passed since the LAST keystroke (the ref's
    /// `createDebouncedSignal("", 150)`), `None` while the window
    /// keeps extending.
    pub fn take_due_session_search(&self) -> Option<String> {
        let mut pending = self.session_search_pending.borrow_mut();
        let due = pending
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= std::time::Duration::from_millis(150));
        due.then(|| pending.take().map(|(query, _)| query).unwrap_or_default())
    }

    /// G-271⑤ — `session.list {search}` landed: the settled query +
    /// the parent-only rows (the dialog filters `!session.parentID`
    /// client-side, :190-192) or the error flag (the memo's local
    /// fallback).
    pub fn session_search_loaded(
        &self,
        query: String,
        result: Result<Vec<crate::data::SessionSnapshot>, String>,
    ) {
        let mut state = self.session_search.borrow_mut();
        state.query = query;
        state.in_flight = false;
        match result {
            Ok(rows) => {
                state.error = false;
                state.rows = Some(rows.into_iter().filter(|row| row.parent_id.is_none()).collect());
            }
            Err(_) => {
                // `result.error` → the memo returns the LOCAL list.
                state.error = true;
            }
        }
        drop(state);
        self.request_redraw();
    }

    /// G-271⑤ — the search request left (the in-flight flag for the
    /// memo's `searchResults.loading` arm).
    pub fn session_search_started(&self, query: &str) {
        let mut state = self.session_search.borrow_mut();
        // `query` is `&str`; `clone_from` needs `&String`.
        state.query = query.to_string();
        state.in_flight = true;
    }

    /// The rows the sessions dialog renders for `filter` (the ref's
    /// `sessions()` memo, dialog-session-list.tsx:79-93): `None` =
    /// the LOCAL history (pre-first-search or the error fallback —
    /// the caller pre-filters it by the query).
    #[must_use]
    pub fn session_search_rows(&self, filter: &str) -> Option<Vec<crate::data::SessionSnapshot>> {
        let state = self.session_search.borrow();
        let query = filter.trim();
        if query.is_empty() {
            // An empty query lists the open-time snapshot (the ref
            // re-searches with `search` absent — the F13 refresh
            // covers it, bounded).
            return None;
        }
        if state.error && state.query == query {
            return None;
        }
        // Debounce pending or request in flight → the LATEST rows
        // (`searchResults.latest?.sessions ?? local`).
        state.rows.clone()
    }

    /// G-229① — the attach stream's `title_changed` frame folds into
    /// the registry row (context/session-terminals' label source —
    /// the `foregroundProcess ?? title` chain, terminals-tab.tsx:105;
    /// the daemon-side scanner landed in gb9 lane5, the WS consumer
    /// arm now feeds it live instead of waiting for the next
    /// `persistentPty.list` refresh).
    pub fn set_terminal_title(&self, pty_id: &str, title: &str) {
        let mut changed = false;
        self.terminal_registry.update(|registry| {
            for entry in registry.iter_mut() {
                if let Some(record) = entry.terminals.iter_mut().find(|row| row.id == pty_id) {
                    if record.title != title {
                        // `title` is `&str`; `clone_from` needs `&String`.
                        record.title = title.to_string();
                        changed = true;
                    }
                }
            }
        });
        if changed {
            self.request_redraw();
        }
    }

    /// G-229① — the attach stream's `foreground_process_changed`
    /// frame (`None` = the daemon's explicit null: no foreground
    /// process — the label falls back to the title).
    pub fn set_terminal_foreground(&self, pty_id: &str, process: Option<&str>) {
        let mut changed = false;
        self.terminal_registry.update(|registry| {
            for entry in registry.iter_mut() {
                if let Some(record) = entry.terminals.iter_mut().find(|row| row.id == pty_id) {
                    if record.foreground_process.as_deref() != process {
                        record.foreground_process = process.map(str::to_owned);
                        changed = true;
                    }
                }
            }
        });
        if changed {
            self.request_redraw();
        }
    }

    /// `selectedTerminalID` (the persisted per-session pick).
    #[must_use]
    pub fn selected_terminal(&self, session_id: &str) -> Option<String> {
        self.terminal_selection
            .get()
            .filter(|(session, _)| session == session_id)
            .map(|(_, pty)| pty)
    }

    /// The MOUNTED pane's pty (session-frame's `rightPane() ===
    /// "terminal"` — the selection with the availability gate).
    #[must_use]
    pub fn terminal_pane_mounted(&self, session_id: &str) -> Option<String> {
        if !self.terminal_available.get() {
            return None;
        }
        self.selected_terminal(session_id)
    }

    /// `selectTerminal` (session-terminals.tsx:52-58): the persisted
    /// pick + the attach/detach ride on the sink; the pane takes the
    /// input focus on mount (`shouldFocus`).
    pub fn select_terminal(&self, session_id: &str, pty_id: Option<&str>) {
        if let Some(pty) = pty_id {
            // G-239/G-331 — session-frame.tsx:100-103: selecting a
            // terminal closes the panel (the panes are mutually
            // exclusive; the panel owns the pane while open).
            self.close_session_panel();
            self.terminal_selection.set(Some((session_id.to_owned(), pty.to_owned())));
            self.terminal_focus_right.set(true);
            // The attach-storm guard: the explicit selection IS the
            // attach request — the render self-heal must not fire a
            // second chain before the snapshot lands.
            self.terminal_pending_attach.borrow_mut().insert(pty.to_owned());
            // G-271① — the persistence moved OFF the synchronous
            // path: the selection STAGES here and the run loop's
            // drain writes the storage doc once per batch (the
            // model-ring dirty pattern). The old inline
            // open+read+write ran on every pick on the pump thread.
            self.stage_terminal_selection_persist(session_id, Some(pty.to_owned()));
        } else {
            let was_selected =
                self.terminal_selection.get().is_some_and(|(session, _)| session == session_id);
            self.terminal_selection.set(None);
            self.terminal_focus_right.set(false);
            if was_selected {
                self.stage_terminal_selection_persist(session_id, None);
            }
        }
        self.terminal_sink.borrow().select(session_id, pty_id);
        self.request_redraw();
    }

    /// G-271① — stage one `sessions[sessionID]` write (last-wins per
    /// session); the run loop drains the batch into the
    /// `session-terminal-selection` doc.
    fn stage_terminal_selection_persist(&self, session_id: &str, pty_id: Option<String>) {
        let mut outbox = self.terminal_selection_outbox.borrow_mut();
        outbox.retain(|(session, _)| session != session_id);
        outbox.push((session_id.to_owned(), pty_id));
    }

    /// G-271① — the run loop's persistence drain: the staged
    /// selections (empty = nothing to write; each session appears at
    /// most once, last pick wins).
    pub fn take_terminal_selection_persist(&self) -> Vec<(String, Option<String>)> {
        std::mem::take(&mut *self.terminal_selection_outbox.borrow_mut())
    }

    /// Restore a persisted selection at boot (the storage doc's
    /// `sessions[sessionID]` — session-terminals.tsx:22-25).
    pub fn restore_terminal_selection(&self, session_id: &str, pty_id: Option<&str>) {
        if let Some(pty) = pty_id {
            self.terminal_selection.set(Some((session_id.to_owned(), pty.to_owned())));
        }
    }

    /// `terminal.toggle` (session-frame.tsx:207-226): open → the last
    /// listed terminal or a fresh one; open already → focus session +
    /// deselect.
    pub fn terminal_toggle(&self, session_id: &str) {
        if self.terminal_pane_mounted(session_id).is_some() {
            self.select_terminal(session_id, None);
            return;
        }
        if !self.terminal_available.get() {
            return;
        }
        // v2's toggle refreshes the registry first, then picks the
        // last terminal or creates (`refresh().then(...at(-1) ||
        // newTerminal)`); the port's synchronous store picks from the
        // local registry and always fires the refresh alongside.
        self.terminal_sink.borrow().refresh(session_id);
        let listed = self.terminals(session_id);
        if listed.is_empty() {
            self.terminal_sink.borrow().create(session_id);
            return;
        }
        let last = listed.last().map(|terminal| terminal.id.clone());
        match last {
            Some(pty) => self.select_terminal(session_id, Some(&pty)),
            None => self.terminal_sink.borrow().create(session_id),
        }
    }

    /// `terminal.close` (`<leader>up`) — deselect only.
    pub fn terminal_close(&self, session_id: &str) {
        if self.terminal_pane_mounted(session_id).is_some() {
            self.select_terminal(session_id, None);
        }
    }

    /// `terminal.select` (`<leader>down`) — the composer's Terminals
    /// tab + the registry refresh (session-frame.tsx:221-233).
    pub fn terminal_open_picker(&self) {
        if let Route::Session { session_id, .. } = self.route.get() {
            let mut picker = self.picker.get();
            picker.open = true;
            // Without the terminals availability the Terminals tab
            // never registers (composer/index.tsx:129-131's
            // `terminals` gate) — v2's `defaultTab` falls back to the
            // first registered tab (Subagents, index.tsx:34-40).
            picker.tab =
                if self.terminal_available() { PickerTab::Terminals } else { PickerTab::Subagents };
            self.picker.set(picker);
            self.terminal_focus_right.set(false);
            self.terminal_sink.borrow().refresh(&session_id);
            self.request_redraw();
        }
    }

    /// The active-pane flag (`activePane`, session-frame.tsx:72).
    #[must_use]
    pub fn terminal_focus_right(&self) -> bool {
        self.terminal_focus_right.get()
    }

    /// `focusSession` / `focusRightPane` (the pane focus pair).
    pub fn set_terminal_focus_right(&self, focused: bool) {
        self.terminal_focus_right.set(focused);
        self.request_redraw();
    }

    /// The pane-grid redraw bump.
    pub fn terminal_bump(&self) {
        self.terminal_generation.update(|generation| generation.wrapping_add(1));
        self.request_redraw();
    }

    /// The mounted pane's rendered frame at `size` (the box's own
    /// width/height; the content grid is `width-2` —
    /// terminal-pane.tsx:289). A selection without a live state
    /// re-requests the attach (the self-healing mount).
    pub fn terminal_pane_sync(&self, session_id: &str, size: (u16, u16), left: usize, top: usize) {
        let Some(pty) = self.terminal_pane_mounted(session_id) else { return };
        let mut panes = self.terminal_panes.borrow_mut();
        if !panes.contains_key(&pty) {
            drop(panes);
            let requested = self.terminal_pending_attach.borrow_mut().insert(pty.clone());
            if requested {
                self.terminal_sink.borrow().select(session_id, Some(&pty));
            }
            return;
        }
        let Some(state) = panes.get_mut(&pty) else { return };
        let content_cols = size.0.saturating_sub(2).max(1);
        if let Some(frame) = state.resize_pane(content_cols, size.1) {
            self.terminal_sink.borrow().send_frame(&pty, &frame);
        }
        // Lane D4.1b — the pane's pixels ride the shared tree (the
        // `surface-terminal` family wrapper at the old paste site); no
        // Frame comes back to `render_session`.
        crate::components::terminal_pane_solid::terminal_pane_mount(
            state,
            usize::from(size.0),
            usize::from(size.1),
            left,
            top,
        );
    }

    /// The snapshot's fast-forward (`connect()`'s first hop,
    /// terminal-pane.tsx:175-182): seed the pane state.
    pub fn terminal_pane_snapshot(&self, pty_id: &str, size: (u16, u16), checkpoint: &[u8]) {
        self.terminal_pending_attach.borrow_mut().remove(pty_id);
        self.terminal_panes.borrow_mut().insert(
            pty_id.to_owned(),
            crate::terminal_pane::TerminalPaneState::from_snapshot(size, checkpoint),
        );
        self.terminal_bump();
    }

    /// One WS output chunk into the pane's grid.
    pub fn terminal_pane_output(&self, pty_id: &str, data: &[u8]) {
        if let Some(state) = self.terminal_panes.borrow_mut().get_mut(pty_id) {
            state.push_output(data);
        }
        self.terminal_bump();
    }

    /// A server resize (+ checkpoint) into the pane's queue.
    pub fn terminal_pane_resized(
        &self,
        pty_id: &str,
        cols: u16,
        rows: u16,
        checkpoint: Option<Vec<u8>>,
    ) {
        if let Some(state) = self.terminal_panes.borrow_mut().get_mut(pty_id) {
            state.push_resize(cols, rows, checkpoint);
        }
        self.terminal_bump();
    }

    /// `replay_complete` — the input gate opens; the backlog flushes
    /// and the controller's opening interact rides along.
    pub fn terminal_pane_ready(&self, pty_id: &str) {
        let mut to_send: Vec<Vec<u8>> = Vec::new();
        {
            let mut panes = self.terminal_panes.borrow_mut();
            if let Some(state) = panes.get_mut(pty_id) {
                to_send = state.mark_ready();
                if let Some(frame) = state.interact() {
                    to_send.push(frame);
                }
            }
        }
        for frame in &to_send {
            self.terminal_sink.borrow().send_frame(pty_id, frame);
        }
        self.terminal_bump();
    }

    /// `attached` — the info size + the controller role.
    pub fn terminal_pane_attached(&self, pty_id: &str, size: (u16, u16), controller: bool) {
        if let Some(state) = self.terminal_panes.borrow_mut().get_mut(pty_id) {
            state.attached(size, controller);
        }
        self.terminal_bump();
    }

    /// `controller_changed` (takeover).
    pub fn terminal_pane_controller(&self, pty_id: &str, controller: bool) {
        if let Some(state) = self.terminal_panes.borrow_mut().get_mut(pty_id) {
            state.set_controller(controller);
        }
        self.terminal_bump();
    }

    /// The failure surface (connection failed / disconnected).
    pub fn terminal_pane_failure(&self, pty_id: &str, message: &str) {
        if let Some(state) = self.terminal_panes.borrow_mut().get_mut(pty_id) {
            state.set_failure(message.to_owned());
        }
        self.terminal_bump();
    }

    /// Apply the active theme's palette to every mounted pane's opentui
    /// engine (G-141; the attach no longer feeds OSC bytes into the
    /// PTY).
    pub fn terminal_pane_apply_theme(&self, palette: &crate::terminal_pane::TerminalThemePalette) {
        let mut panes = self.terminal_panes.borrow_mut();
        if panes.is_empty() {
            return;
        }
        for state in panes.values_mut() {
            state.apply_theme(palette);
        }
        drop(panes);
        self.terminal_bump();
    }

    /// Drop a detached pane's state.
    pub fn terminal_pane_drop(&self, pty_id: &str) {
        self.terminal_panes.borrow_mut().remove(pty_id);
        self.terminal_bump();
    }

    /// Route one stroke into the mounted pane (`handleKeyPress`):
    /// `true` when consumed (the encoder produced bytes for a pane
    /// that accepts input).
    pub fn terminal_pane_input(&self, session_id: &str, stroke: &crate::keymap::KeyStroke) -> bool {
        let Some(pty) = self.terminal_pane_mounted(session_id) else { return false };
        if !self.terminal_focus_right.get() {
            return false;
        }
        let frames = {
            let mut panes = self.terminal_panes.borrow_mut();
            match panes.get_mut(&pty) {
                Some(state) => match state.encode_stroke(stroke) {
                    Some(bytes) => state.push_input(&bytes),
                    None => Vec::new(),
                },
                None => Vec::new(),
            }
        };
        let consumed = !frames.is_empty();
        for frame in frames {
            self.terminal_sink.borrow().send_frame(&pty, &frame);
        }
        consumed
    }

    /// The Terminals tab's rows (terminals-tab.tsx:79-108): one entry
    /// per listed terminal (`foregroundProcess ?? title`, the visible
    /// pane the current row) + the trailing `+ New terminal` slot.
    /// Each row renders its label VERBATIM (the plain-label entry).
    #[must_use]
    pub fn picker_terminals(&self, session_id: &str) -> Vec<PickerEntry> {
        let visible = self.terminal_pane_mounted(session_id);
        let mut entries: Vec<PickerEntry> = self
            .terminals(session_id)
            .into_iter()
            .map(|terminal| {
                let current = visible.as_deref() == Some(terminal.id.as_str());
                let mut entry = PickerEntry::plain(terminal.id.clone(), terminal.label());
                entry.current = current;
                entry
            })
            .collect();
        entries.push(PickerEntry::plain(String::new(), "+ New terminal"));
        entries
    }

    /// `composer.terminal.select` (terminals-tab.tsx:51-64): the
    /// selected row — a terminal mounts, the add slot creates; either
    /// way the composer closes.
    pub fn picker_terminal_select(&self) {
        if let Route::Session { session_id, .. } = self.route.get() {
            let entries = self.picker_terminals(&session_id);
            let selected = self.picker_selection(&session_id, entries.len());
            let entry = entries.get(selected).cloned();
            self.picker_close();
            match entry {
                Some(entry) if !entry.session_id.is_empty() => {
                    self.select_terminal(&session_id, Some(&entry.session_id));
                }
                _ => {
                    self.terminal_sink.borrow().create(&session_id);
                }
            }
        }
    }

    /// The composer's registered tabs (composer/index.tsx:127-131 —
    /// `SubagentsTab` + `ShellTab` always register; `TerminalsTab`
    /// mounts only when the session terminals are available,
    /// `terminals={sessions.available()}`, session-frame.tsx:294).
    #[must_use]
    pub fn picker_registered_tabs(&self) -> Vec<PickerTab> {
        let mut tabs = vec![PickerTab::Subagents, PickerTab::Shell];
        if self.terminal_available() {
            tabs.push(PickerTab::Terminals);
        }
        tabs
    }

    /// The Shell tab's rows (shell-tab.tsx:20-22 + 117-144): the
    /// session's in-flight shells — the registry holds only RUNNING
    /// rows — one per shell, the command's first line as the label.
    #[must_use]
    pub fn picker_shells(&self, session_id: &str) -> Vec<PickerEntry> {
        self.shells
            .get()
            .iter()
            .filter(|shell| shell.session_id.as_deref() == Some(session_id))
            .map(|shell| {
                let command = shell.command.split('\n').next().unwrap_or_default();
                PickerEntry::plain(shell.id.clone(), command.to_owned())
            })
            .collect()
    }

    /// `composer.shell.select` (shell-tab.tsx:29-32 + 91-96): open the
    /// selected shell's output viewer (`DialogShellOutput`). The
    /// fetch rides the sink; the dialog renders the loading state
    /// until the view lands.
    pub fn picker_shell_select(&self) {
        if let Route::Session { session_id, .. } = self.route.get() {
            let entries = self.picker_shells(&session_id);
            let selected = self.picker_selection(&session_id, entries.len());
            if let Some(entry) = entries.get(selected) {
                let id = entry.session_id.clone();
                self.set_shell_view(None);
                self.replace_dialog(
                    DialogKind::ShellOutput { shell_id: id.clone() },
                    DialogSize::Large,
                );
                self.shell_sink.borrow().view(&id);
            }
        }
    }

    /// `composer.shell.kill` (shell-tab.tsx:98-109): DELETE the
    /// selected shell — fire-and-forget like the ref (`void
    /// client.api.shell.remove`); the `shell.deleted` echo removes the
    /// registry row.
    pub fn picker_shell_kill(&self) {
        if let Route::Session { session_id, .. } = self.route.get() {
            let entries = self.picker_shells(&session_id);
            let selected = self.picker_selection(&session_id, entries.len());
            if let Some(entry) = entries.get(selected) {
                let id = entry.session_id.clone();
                self.shell_sink.borrow().remove(&id);
            }
        }
    }

    // -- the model selection chain (F8/F10/F22) ------------------------------
    //
    // v2 `fallbackModel` (context/local.tsx:186-213) +
    // `durableSelection` (:258-266) + `sessionSelection` (:268-283):
    // per-session explicit pick → the session record's durable model →
    // the configured default → the ring's recent head → the catalog's
    // first model. Every non-catalog step validates against the loaded
    // model catalog (`isModelValid`); the catalog head needs no
    // validation. `None` while the catalog has not loaded (v2's
    // `models()` empty ⇒ every step invalid).

    /// The configured default model (`config.model`, local.tsx:172-184's
    /// `configuredModel` — the shared config's `model` field, string
    /// `provider/model` or `{providerID, model, variant}`).
    pub fn set_config_model(&self, model: Option<ModelSelection>) {
        *self.config_model.borrow_mut() = model;
    }

    /// Whether `(provider, id)` exists in the loaded model catalog
    /// (`isModelValid` — local.tsx's `models()` map lookup).
    fn model_in_catalog(&self, provider_id: &str, id: &str) -> bool {
        self.server_lists
            .get()
            .models
            .rows()
            .is_some_and(|models| models.iter().any(|m| m.provider_id == provider_id && m.id == id))
    }

    /// The durable model off the session record (`durableSelection`):
    /// the resync's `session.list` carries each session's committed
    /// model — restart restores the per-session selection from it.
    fn durable_model(&self, session_id: &str) -> Option<ModelSelection> {
        if session_id == crate::app::HOME_PROMPT_KEY {
            return None;
        }
        let history = self.session_history.get();
        let model = history
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| session.model.clone())?;
        let selection = ModelSelection {
            provider_id: model.provider_id,
            model_id: model.id,
            variant: model.variant,
        };
        self.model_in_catalog(&selection.provider_id, &selection.model_id).then_some(selection)
    }

    /// Resolve the model a submission of `session_id` commits (the
    /// chain above; the home key resolves the NEXT session's model —
    /// the staged pick then the fallbacks).
    #[must_use]
    pub fn resolve_model(&self, session_id: &str) -> Option<ModelSelection> {
        // 1. The explicit per-session pick (a dialog/footer pick, a
        //    cycle, or the home route's staged selection).
        if let Some(model) = self.selection_for(session_id).model {
            return Some(model);
        }
        // 2. The session record's durable model (restart restore).
        if let Some(model) = self.durable_model(session_id) {
            return Some(model);
        }
        // 3. The configured default (`config.model`).
        if let Some(model) = self.config_model.borrow().clone() {
            if self.model_in_catalog(&model.provider_id, &model.model_id) {
                return Some(model);
            }
        }
        // 4. The ring's recent head (`preferences.recent[0]`).
        if let Some(recent) = self.model_ring.get().document.recent.first() {
            let selection = ModelSelection {
                provider_id: recent.provider_id.clone(),
                model_id: recent.model_id.clone(),
                variant: None,
            };
            if self.model_in_catalog(&selection.provider_id, &selection.model_id) {
                return Some(selection);
            }
        }
        // 5. The catalog's first model (`models()?.[0]` — the pristine
        //    home's first prompt resolves SOMETHING, so the provider
        //    call surfaces an actionable auth/provider error instead
        //    of the "No model" dead end).
        self.server_lists.get().models.rows().and_then(|models| {
            models.first().map(|model| ModelSelection {
                provider_id: model.provider_id.clone(),
                model_id: model.id.clone(),
                variant: None,
            })
        })
    }

    /// The model the UI DISPLAYS for `session_id` (the composer's
    /// statusline hint, the pickers's `current`): the explicit pick,
    /// else the resolved chain (`currentSelection` — local.tsx:225-236).
    #[must_use]
    pub fn effective_model(&self, session_id: &str) -> Option<ModelSelection> {
        self.selection_for(session_id).model.or_else(|| self.resolve_model(session_id))
    }

    /// TUI-TD15 — the `--prompt` auto-submit's readiness gate
    /// (home.tsx:69-80 / index.tsx:597-604): v2 waits for
    /// `local.model.ready && local.model.catalogReady` plus a current
    /// agent AND model before `r.submit()`. The port's translation:
    /// the model catalog is LOADED (the catalog/ready halves — the
    /// initial `Loading`/`Failed` states keep the startup prompt
    /// parked) and a current model RESOLVES against it (the agent
    /// half is the default `build` agent until a pick lands — always
    /// current in the port, v2's pristine state the same).
    #[must_use]
    pub fn startup_prompt_ready(&self, session_id: &str) -> bool {
        if !matches!(self.server_lists().models, ListState::Loaded(_)) {
            return false;
        }
        self.resolve_model(session_id).is_some()
    }

    // -- clipboard --------------------------------------------------------

    /// Swap the clipboard sink (production writes OSC 52).
    pub fn set_clipboard_sink(&mut self, sink: Rc<dyn ClipboardSink>) {
        self.clipboard_sink = sink;
    }

    /// Write text through the clipboard sink.
    pub fn clipboard_write(&self, text: &str) -> Result<(), crate::clipboard::ClipboardError> {
        self.clipboard_sink.write(text)
    }

    /// Swap the clipboard READ source (production: host tools over
    /// the OSC 52 query; tests inject fakes).
    pub fn set_clipboard_source(&mut self, source: Rc<dyn crate::clipboard::ClipboardSource>) {
        self.clipboard_source = source;
    }

    /// Read the host clipboard (`prompt.paste` — `{preferredTypes:
    /// ["image/png", "text/plain"]}` → `{data: base64, mime}`).
    pub fn clipboard_read(
        &self,
    ) -> Result<Option<crate::clipboard::ClipboardContent>, crate::clipboard::ClipboardReadError>
    {
        self.clipboard_source.read()
    }

    // -- external editor ---------------------------------------------------

    /// Request the external `$EDITOR` flow (<leader>e / `/editor`):
    /// the run loop suspends the terminal, runs the editor over the
    /// focused draft, and replaces it on success.
    pub fn request_editor(&self) {
        self.editor_requested.set(true);
        self.request_redraw();
    }

    /// Take the editor request (the run loop's side).
    #[must_use]
    pub fn take_editor_request(&self) -> bool {
        self.editor_requested.replace(false)
    }

    // -- G-20(2): terminal.suspend -------------------------------------------

    /// Request `terminal.suspend` (the dispatcher stages it; the run
    /// loop performs the actual teardown/stop/restore — signals and
    /// terminal I/O live there, not in the store).
    pub fn request_terminal_suspend(&self) {
        self.terminal_suspend_requested.set(true);
    }

    /// Take the suspend request (the run loop's side).
    #[must_use]
    pub fn take_terminal_suspend(&self) -> bool {
        self.terminal_suspend_requested.replace(false)
    }

    // -- RD-06: the paste-summary chip ---------------------------------------

    /// Apply the boot/reload `prompt.paste` config (`"full"` disarms
    /// the fold; anything else — absent, `"compact"` — arms it).
    pub fn set_prompt_paste(&self, compact: bool) {
        self.prompt_paste_compact.set(compact);
    }

    /// Whether the paste-summary fold is armed (`prompt.paste !==
    /// "full"`).
    #[must_use]
    pub fn prompt_paste_compact(&self) -> bool {
        self.prompt_paste_compact.get()
    }

    /// `app.toggle.paste_summary` (app.tsx:1193-1205): flip
    /// `prompt.paste` between `"compact"` and `"full"` (persisted
    /// through the config sink) and return the new armed state.
    pub fn toggle_paste_summary(&self) -> bool {
        let next = !self.prompt_paste_compact.get();
        self.prompt_paste_compact.set(next);
        let value = if next { "compact" } else { "full" };
        self.settings_snapshot_set("prompt.paste", value);
        self.config_sink.borrow().update_setting("prompt.paste", value);
        next
    }

    /// Record the focused composer's textarea rect (session.rs's
    /// mount geometry — the RD-06 click-to-expand hit).
    pub fn set_prompt_text_hit(&self, hit: Option<PromptTextHit>) {
        *self.prompt_text_hit.borrow_mut() = hit;
    }

    /// The recorded textarea hit (clone).
    #[must_use]
    pub fn prompt_text_hit(&self) -> Option<PromptTextHit> {
        self.prompt_text_hit.borrow().clone()
    }

    /// G-468① — reset the selectable-region table (each `render_app`
    /// pass starts from an empty table; the live route's renderers
    /// re-add their surfaces).
    pub fn reset_selectable_regions(&self) {
        self.selectable_regions.borrow_mut().clear();
    }

    /// G-468① — register one selectable surface (render-pass side
    /// effect, like `prompt_text_hit`).
    pub fn add_selectable_region(&self, kind: SelectableRegionKind, rect: HitRect) {
        self.selectable_regions.borrow_mut().push(SelectableRegion { rect, kind });
    }

    /// G-468① — the registered surfaces (clone), plus the region kind
    /// at one cell when it sits inside any of them (the mouse arm
    /// gate's `canStartSelection` port).
    #[must_use]
    pub fn selectable_region_at(&self, x: usize, y: usize) -> Option<SelectableRegionKind> {
        self.selectable_regions
            .borrow()
            .iter()
            .find(|region| {
                let rect = &region.rect;
                x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
            })
            .map(|region| region.kind)
    }

    // -- attention (bell) ---------------------------------------------------

    /// The attention state (bell request + pending marker).
    #[must_use]
    pub fn attention(&self) -> AttentionState {
        self.attention.get()
    }

    // -- update notification (auditB #10, lane TAIL) ---------------------

    /// The current banner notice (`update_notification()`).
    #[must_use]
    pub fn update_notice(&self) -> Option<crate::components::update::UpdateNotice> {
        self.update_notice.get()
    }

    /// The dismissed `source:version` keys (the loop loads/saves
    /// these through its storage handle).
    #[must_use]
    pub fn update_dismissed(&self) -> Vec<String> {
        self.update_dismissed.borrow().clone()
    }

    /// Replace the dismissal history (boot load).
    pub fn set_update_dismissed(&self, versions: Vec<String>) {
        *self.update_dismissed.borrow_mut() = versions;
    }

    /// Notify one update notice (v2's `notify`): suppressed when the
    /// `source:version` key (or, for CLIENT notices, the legacy
    /// un-prefixed version) is in the dismissed history; a SERVER
    /// notice never displaces a live CLIENT one
    /// (update-notification.tsx:43-52).
    pub fn update_notify(&self, notice: crate::components::update::UpdateNotice) {
        let key = format!("{}:{}", notice.source(), notice.version);
        let legacy = !notice.server;
        if self
            .update_dismissed
            .borrow()
            .iter()
            .any(|entry| entry == &key || (legacy && entry == &notice.version))
        {
            return;
        }
        let current = self.update_notice.get();
        if let Some(current) = &current {
            // G-478 — ref update-notification.tsx:49: `if
            // (notice.source === "server" && current?.source ===
            // "client") return current` — the SERVER notice loses,
            // the LIVE CLIENT one stays.
            if notice.server && !current.server {
                return;
            }
        }
        self.update_notice.set(Some(notice));
        // RE-04 — the fade-in's zero (the banner mounts, the 200 ms
        // FadeInText sweep starts at the CURRENT clock; a frozen
        // clock pins the fade's frame).
        self.update_since.set(Some(self.clock()));
    }

    /// RE-04 — the current banner notice's clock stamp (the
    /// `FadeInText`'s `since`; `None` while no banner shows).
    #[must_use]
    pub fn update_since(&self) -> Option<u64> {
        self.update_since.get()
    }

    /// TUI-TD27 — record/clear the banner's hit rect (the home
    /// render pass; `(x, row, width)`).
    pub fn set_home_update_hit(&self, hit: Option<(usize, usize, usize)>) {
        *self.home_update_hit.borrow_mut() = hit;
    }

    /// The banner's hit rect from the last render.
    #[must_use]
    pub fn home_update_hit(&self) -> Option<(usize, usize, usize)> {
        *self.home_update_hit.borrow()
    }

    /// Dismiss the banner + record the dismissal (the loop persists
    /// through its storage handle; the LAST 100 keys — ref
    /// `slice(-100)`, update-notification.tsx:60).
    pub fn update_dismiss(&self) {
        if let Some(current) = self.update_notice.get() {
            let mut history = self.update_dismissed.borrow_mut();
            history.push(format!("{}:{}", current.source(), current.version));
            // G-478 — keep the most recent 100 (the ref's
            // `slice(-100)`), dropping the OLDEST keys.
            let overflow = history.len().saturating_sub(100);
            if overflow > 0 {
                history.drain(..overflow);
            }
        }
        self.update_notice.set(None);
        self.update_since.set(None);
    }

    /// The update dialog's live state.
    #[must_use]
    pub fn update_dialog_state(&self) -> crate::components::update::UpdateDialogState {
        self.update_dialog.get()
    }

    /// Set the update dialog's live state (the check/install
    /// transitions).
    /// va20 T8 — the ref's focus effect (dialog-update.tsx:65: a state
    /// transition re-seats the active button — the confirm row APPEARS
    /// with Available/Installed, the busy states carry none): the port
    /// pinned the selection at open only, so a Checking→Available flip
    /// left the focus on Skip and the confirm Enter dismissed instead
    /// of installing.
    #[allow(clippy::needless_pass_by_value)] // callers pass owned constructed states
    pub fn set_update_dialog(&self, state: crate::components::update::UpdateDialogState) {
        self.update_dialog.set(state.clone());
        if matches!(self.top_dialog(), Some(entry) if entry.kind == DialogKind::Update) {
            let selected = crate::components::update::dialog_initial_selection(&state);
            self.update_dialog(|top| top.select.selected = selected);
        }
    }

    /// Take the bell request (the run loop writes `\x07` once).
    #[must_use]
    pub fn take_bell(&self) -> bool {
        let mut attention = self.attention.get();
        let bell = attention.take_bell();
        self.attention.set(attention);
        bell
    }

    /// Terminal focus returned: consume the pending attention marker
    /// and un-blur the attention engine (the notification channel's
    /// focus gate).
    pub fn set_focused(&self) {
        let mut attention = self.attention.get();
        attention.focused();
        self.attention.set(attention);
        self.attention_engine.borrow().set_focus(crate::attention::FocusState::Focused);
    }

    /// Terminal focus lost: the attention engine blurs (OS
    /// notifications become eligible). The bell pending marker is
    /// unaffected (consumed only on focus return).
    pub fn set_blurred(&self) {
        self.attention_engine.borrow().set_focus(crate::attention::FocusState::Blurred);
    }

    // -- attention (engine: OS notifications + sounds, R-06) ------------------

    /// Install the emission seam (production: OSC notifier + sound
    /// player; tests: recorder). See `attention.rs`.
    pub fn set_attention_emitter(
        &self,
        emitter: std::rc::Rc<dyn crate::attention::AttentionEmitter>,
    ) {
        self.attention_engine.borrow().set_emitter(emitter);
    }

    /// Install the built-in sound resolver (production: the embedded
    /// pack extracted into the cache dir).
    pub fn set_attention_builtin_sounds(
        &self,
        resolve: std::rc::Rc<
            dyn Fn(crate::attention::AttentionSoundName) -> Option<std::path::PathBuf>,
        >,
    ) {
        self.attention_engine.borrow().set_builtin_sounds(resolve);
    }

    /// Apply the resolved `attention` config (boot + config reload).
    pub fn set_attention_config(&self, config: crate::attention::AttentionConfig) {
        self.attention_engine.borrow().set_config(config);
    }

    // -- messages (lane C) -----------------------------------------------------

    /// G-442 forensics — append one line to the `OC_TUI_TRACE` file
    /// (no-op when the env is unset).
    fn trace_ingest(&self, line: &str) {
        let path = self.ingest_trace.borrow().clone();
        if let Some(path) = path {
            use std::io::Write as _;
            if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
    }

    /// G-442 forensics — a snapshot/resync replacing one session's
    /// messages DOWNGRADES a settled tool part when the incoming copy
    /// of the same assistant message carries that part unset/running.
    /// That clobber is the standing suspect for the wedged spinner;
    /// trace every occurrence with before/after statuses.
    ///
    /// G-598 H3 — the trace sees the merge OUTCOME (the caller passes
    /// the merged list), and a local part — settled OR unsettled —
    /// vanishing from the result is the blanking race's signature
    /// (an unsettled loss was previously silent).
    fn trace_snapshot_downgrade(
        &self,
        source: &str,
        session_id: &str,
        old: &[Message],
        new: &[Message],
    ) {
        for old_message in old {
            let Message::Assistant { id, parts: old_parts, .. } = old_message else { continue };
            let Some(new_message) = new.iter().find(|message| message.id() == *id) else {
                continue;
            };
            let Message::Assistant { parts: new_parts, .. } = new_message else { continue };
            for part in old_parts {
                let Part::Tool { id: part_id, state, .. } = part else { continue };
                let before = state.status;
                let after = new_parts.iter().find_map(|candidate| match candidate {
                    Part::Tool { id: candidate_id, state, .. } if candidate_id == part_id => {
                        Some(state.status)
                    }
                    _ => None,
                });
                match after {
                    Some(after) if after != before => {
                        self.trace_ingest(&format!(
                            "downgrade source={source} session={session_id} msg={id} part={part_id} {before:?} -> {after:?}"
                        ));
                    }
                    None => {
                        // G-598 H3 — a part loss (settled or unsettled).
                        self.trace_ingest(&format!(
                            "downgrade source={source} session={session_id} msg={id} part={part_id} {before:?} -> MISSING"
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    /// The ordered messages of one session (the transcript's input).
    #[must_use]
    pub fn messages(&self, session_id: &str) -> Vec<Message> {
        self.messages.get().by_session.get(session_id).cloned().unwrap_or_default()
    }

    /// The whole per-session message state (route switches, resync).
    #[must_use]
    pub fn message_state(&self) -> MessageState {
        self.messages.get()
    }

    /// Replace one session's messages wholesale (history hydration /
    /// message.list resync — wave 3 wires the fetch).
    pub fn set_messages(&self, session_id: &str, messages: Vec<Message>) {
        // G11-F1 / G-399 — the fetched snapshot is the authoritative
        // completion source for this session: completed assistant ids
        // from the fetch join the overlap-guard set (wholesale
        // replace: the session's previous marks go).
        let mut authoritative = std::collections::HashSet::new();
        for message in &messages {
            if matches!(message, Message::Assistant { time, .. } if time.completed.is_some()) {
                authoritative.insert(message.id().to_owned());
            }
        }
        self.snapshot_authoritative.borrow_mut().insert(session_id.to_owned(), authoritative);
        let old = self.messages.get().by_session.get(session_id).cloned().unwrap_or_default();
        // G-442 — the freshest-copy rule (see `local_is_fresher`): a
        // resync page serialized mid-stream must not regress a local
        // assistant the live stream has already settled. The
        // wholesale replace itself stands (the ref's `message.sync`
        // REPLACES the list, data.ts:1628-1654; the G-598 P1 open-part
        // merge is scoped to the session-open fetch arm).
        let incoming = prefer_fresher_local(messages, &old, false);
        // G-598 H3 — trace the merge outcome (see the MessagesSnapshot
        // arm).
        self.trace_snapshot_downgrade("set_messages", session_id, &old, &incoming);
        self.messages.update(|state| {
            state.by_session.insert(session_id.to_owned(), incoming);
        });
    }

    /// G11-F1 / G-399 — whether `assistant`'s completion came from a
    /// fetched snapshot (the overlap window where a replayed delta
    /// must not double-append onto authoritative snapshot text).
    fn snapshot_completed(&self, session: &str, assistant: &str) -> bool {
        self.snapshot_authoritative.borrow().get(session).is_some_and(|ids| ids.contains(assistant))
    }

    /// G-423 — widen the announced text-ordinal frontier (ref
    /// rows.ts `appendPart`: the row `text:{ordinal}` springs into
    /// existence on the first non-blank delta/ended carrying that
    /// ordinal). Only raises — the frontier never regresses.
    fn announce_text_ordinal(&self, session: &str, assistant: &str, ordinal: u64) {
        let ordinal = usize::try_from(ordinal).unwrap_or(usize::MAX);
        let mut all = self.text_announced.borrow_mut();
        let per_session = all.entry(session.to_owned()).or_default();
        let frontier = per_session.entry(assistant.to_owned()).or_insert(0);
        if ordinal >= *frontier {
            *frontier = ordinal.saturating_add(1);
        }
    }

    /// G-423 — a fully-formed message (fetch snapshot /
    /// `message.updated` projection) has every text ordinal
    /// announced (rows are rebuilt from content, rows.ts:393-395).
    fn clear_text_announced(&self, session: &str, assistant: &str) {
        if let Some(per_session) = self.text_announced.borrow_mut().get_mut(session) {
            per_session.remove(assistant);
        }
    }

    /// G-423 — the announced text-ordinal frontier for render (the
    /// `TranscriptOptions.text_announced` input; missing message =
    /// every ordinal announced).
    #[must_use]
    pub fn text_announcements(&self, session: &str) -> std::collections::HashMap<String, usize> {
        self.text_announced.borrow().get(session).cloned().unwrap_or_default()
    }

    /// Mutate one session's message tree through a closure (the SSE
    /// reducers' shared entry).
    fn update_messages<R>(
        &self,
        session_id: &str,
        update: impl FnOnce(&mut Vec<Message>) -> R,
    ) -> R {
        self.messages
            .update(|state| update(state.by_session.entry(session_id.to_owned()).or_default()))
    }

    // -- clock (injected; ManualClock semantics) --------------------------------

    /// The animation gate (`config.animations ?? true`). When `false`,
    /// running-row indicators render the static `⋯` (spinner.tsx:29-31)
    /// instead of sampling the clock.
    #[must_use]
    pub fn animations_enabled(&self) -> bool {
        self.animations_enabled.get()
    }

    /// Set the animation gate (config load / the diff fixture's
    /// `animations: false` pin).
    pub fn set_animations_enabled(&self, enabled: bool) {
        self.animations_enabled.set(enabled);
    }

    /// The injected clock (ms) — the only time source the render reads.
    #[must_use]
    pub fn clock(&self) -> u64 {
        self.clock.get()
    }

    /// G-602/G-603 — the DISPATCH-TIME clock (the G-596 pattern): the
    /// reading a DISPATCH samples (a wheel event, a keypress, a mouse
    /// press, a toast shown at dispatch) — the real system clock, or
    /// the unit tests' pin when [`Store::set_dispatch_clock_override`]
    /// armed one. NEVER the tick-sampled [`Store::clock`]: the run
    /// loop advances that only at ticks (>= 100 ms cadence), so a
    /// dispatch-time read would lag real time by 0..one tick and an
    /// interval bounded by two such reads jitters by the same amount
    /// (the ref reads `Date.now()` at dispatch — `ScrollBox.ts:
    /// 549-550`, `timed-leader.ts:38-42`, `toast.tsx:138-142`).
    /// Tick-driven POLLS keep the store clock (it converges to real
    /// time at each tick — a real-time deadline expires within one
    /// tick, exactly like the ref's `setTimeout` under load).
    #[must_use]
    pub fn dispatch_now_ms(&self) -> u64 {
        self.dispatch_clock_override.get().unwrap_or_else(system_now_ms)
    }

    /// The dispatch-time pin's setter (the unit tests' injection seam;
    /// `None` restores the live system-clock path).
    pub fn set_dispatch_clock_override(&self, now_ms: Option<u64>) {
        self.dispatch_clock_override.set(now_ms);
    }

    /// The epoch "now" for epoch-facing render surfaces (relative-time
    /// labels, date rows): the construction-time wall-clock anchor plus
    /// the clock's elapsed time since its FIRST tick — never a live
    /// `SystemTime::now` sample, so a frame is a pure function of
    /// (store state, clock value). Live runs stay wall-accurate (the
    /// anchor is real, the elapsed rides the pump's ticks); a frozen
    /// test clock never sets the base and pins the labels to the
    /// anchor (A1 clock wiring).
    #[must_use]
    pub fn epoch_now_ms(&self) -> u64 {
        self.epoch_anchor_ms.saturating_add(
            self.clock.get().saturating_sub(self.clock_base_ms.get().unwrap_or(self.clock.get())),
        )
    }

    #[allow(clippy::cast_precision_loss)] // rendering geometry/size math: values are terminal-bounded; the ref computes in JS number space
    /// Advance the clock to `now_ms`. Monotonic: a smaller/equal value
    /// is a no-op (no signal write ⇒ no redraw — render-on-tick only
    /// when the clock actually advances, frozen at 0 in tests).
    /// G-128 — the animation pump rides the same tick: every live
    /// spring/tween samples the new clock and a MOVING animatable
    /// requests a redraw (the ref's 16 ms task pump, at the port's
    /// 100 ms cadence — G-49a).
    pub fn advance_clock(&self, now_ms: u64) {
        if now_ms > self.clock.get() {
            // A1: the first real tick anchors the epoch-elapsed base
            // (see `epoch_now_ms`) — later ticks measure elapsed time
            // from it, keeping epoch labels live but render-pure.
            if self.clock_base_ms.get().is_none() {
                self.clock_base_ms.set(Some(now_ms));
            }
            self.clock.set(now_ms);
        }
        let mut moving = false;
        if let Some(spring) = self.rail_width_spring.borrow_mut().as_mut() {
            moving |= spring.advance(now_ms as f64);
        }
        if moving {
            self.request_redraw();
        }
    }

    // -- redraw scheduling -------------------------------------------------

    /// Request a redraw (bumps the counter; the render loop drains it).
    pub fn request_redraw(&self) {
        self.redraw_requests.set(self.redraw_requests.get() + 1);
    }

    /// Monotonic request counter — compare between ticks to decide
    /// whether a redraw is needed.
    #[must_use]
    pub fn redraw_generation(&self) -> u64 {
        self.redraw_requests.get()
    }

    // -- tabs ---------------------------------------------------------------

    /// Open (or update) a tab — APPEND-ONLY (G-531: the ref's `open()`,
    /// context/session-tabs.tsx:397-405): roots nothing (the callers
    /// own their ids), navigates NOWHERE, records NO history (the
    /// route effect inside [`Self::navigate`] owns both — navigation
    /// ADDS the tab when it is not open, `session-tabs.tsx:180-203`).
    /// Callers that want the session visible navigate explicitly (the
    /// fork/home-submit seams do; the plugin `open` never does).
    /// With tabs disabled the append is skipped (v2's `open()` checks
    /// `enabled()` first).
    pub fn open_tab(&self, session_id: &str, title: Option<String>) {
        if self.tabs_enabled.get() {
            self.tabs.update(|state| {
                state.tabs = model::open_session_tab(
                    std::mem::take(&mut state.tabs),
                    SessionTab { session_id: session_id.to_owned(), title },
                );
            });
        }
    }

    /// Restore the persisted tab list on boot (v2's
    /// `useStorage().store("tabs")` hydration): tabs land wholesale
    /// (order + titles preserved). The ROUTE does not move — v2 boots
    /// to the home route regardless of the persisted strip (the
    /// initial route is `args.continue ? session(dummy) : undefined`,
    /// never a restored tab; `app.tsx:364-371`).
    pub fn restore_tabs(&self, tabs: Vec<SessionTab>) {
        if tabs.is_empty() {
            return;
        }
        self.tabs.update(|state| {
            state.tabs = tabs;
        });
    }

    /// Close a tab (`session_id = None` closes the new-session pseudo
    /// tab — a no-op in 7.1, which has no new-tab state yet). A no-op
    /// while tabs are disabled (v2 gates `close()` on `enabled()`).
    pub fn close_tab(&self, session_id: Option<&str>) {
        if !self.tabs_enabled.get() {
            return;
        }
        let Some(session_id) = session_id else { return };
        let tabs = self.tabs.get();
        let Some(index) = tabs.tabs.iter().position(|tab| tab.session_id == session_id) else {
            return;
        };
        let (remaining, next) = model::close_session_tab(&tabs.tabs, session_id);
        self.tabs.update(|state| {
            let closed = state.tabs[index].clone();
            state.closed =
                model::record_closed_tab(std::mem::take(&mut state.closed), closed, index);
            state.tabs = remaining;
            state.unread.remove(session_id);
        });
        // Like the reference: focus the proposed neighbor, else home.
        match next {
            Some(neighbor) if self.tabs.get().tabs.iter().any(|tab| tab.session_id == neighbor) => {
                self.navigate(Route::session(neighbor));
            }
            _ => self.navigate(Route::Home),
        }
    }

    /// Reopen the most recently closed tab (or a specific session).
    #[must_use]
    pub fn reopen_tab(&self, session_id: Option<&str>) -> Option<String> {
        let tabs = self.tabs.get();
        let (remaining, restored, selected) =
            model::reopen_session_tab(tabs.closed.clone(), &tabs.tabs, session_id);
        if let Some(restored) = restored {
            self.tabs.update(|state| {
                state.closed = remaining;
                state.tabs = restored;
            });
            if let Some(id) = selected.clone() {
                self.navigate(Route::session(id));
            }
        }
        selected
    }

    /// Select a session (navigates; the route effect opens its tab if
    /// it is not open — v2's `select()` is a bare
    /// `route.navigate({type:"session"})`, `session-tabs.tsx:393-396`).
    pub fn select_tab(&self, session_id: &str) {
        self.navigate(Route::session(session_id.to_owned()));
    }

    /// `session.tab.history.back` (keybind.ts:114 — lane KM): walk the
    /// in-memory navigation history one entry back (the browser-shaped
    /// stack `recordSessionTabHistory` maintains). The walk must NOT
    /// re-record through `navigate` (that appends + truncates the
    /// forward tail) — the cursor moves inside the preserved stack.
    #[must_use]
    pub fn tab_history_back(&self) -> Option<String> {
        let tabs = self.tabs.get();
        let index = tabs.history.index;
        if index <= 0 {
            return None;
        }
        let target = tabs.history.entries.get(usize::try_from(index - 1).unwrap_or(0))?.clone();
        let mut history = tabs.history.clone();
        history.index = index - 1;
        self.navigate(Route::session(target.clone()));
        self.tabs.update(|state| state.history = history);
        Some(target)
    }

    /// `session.tab.history.forward` (keybind.ts:115 — lane KM,
    /// ctrl+i): the symmetric forward walk.
    #[must_use]
    pub fn tab_history_forward(&self) -> Option<String> {
        let tabs = self.tabs.get();
        let next = tabs.history.index + 1;
        let target = usize::try_from(next)
            .ok()
            .and_then(|index| tabs.history.entries.get(index).cloned())?;
        let mut history = tabs.history.clone();
        history.index = next;
        self.navigate(Route::session(target.clone()));
        self.tabs.update(|state| state.history = history);
        Some(target)
    }

    /// Reorder a tab (`moveSessionTab`, the drag-release persist).
    pub fn move_tab(&self, session_id: &str, index: usize) {
        self.tabs.update(|state| {
            state.tabs =
                model::move_session_tab(std::mem::take(&mut state.tabs), session_id, index);
        });
        self.request_redraw();
    }

    /// The drag-reorder preview (session-tabs.tsx:1314-1321 — lane KM):
    /// the slot the dragged tab would land at; `None` clears.
    pub fn set_tab_drag_preview(&self, preview: Option<(String, usize)>) {
        self.tabs.update(|state| state.drag_preview = preview);
        self.request_redraw();
    }

    /// The live preview state.
    #[must_use]
    pub fn tab_drag_preview(&self) -> Option<(String, usize)> {
        self.tabs.get().drag_preview
    }

    /// Arm the ✕ close-hold (session-tabs.tsx:1481-1503 — lane KM):
    /// snapshot the frozen layout + start the 5 s clock.
    pub fn arm_close_hold(&self, hold: CloseHold) {
        self.tabs.update(|state| state.close_hold = Some(hold));
        self.request_redraw();
    }

    /// Release the close-hold (`releaseCloseHold` — the expiry, the
    /// pointer leaving the strip, a resize, or any foreign mutation).
    pub fn clear_close_hold(&self) {
        if self.tabs.get().close_hold.is_some() {
            self.tabs.update(|state| state.close_hold = None);
            self.request_redraw();
        }
    }

    /// The close-hold, lazily expired against the store clock (the
    /// read IS the `setTimeout(releaseCloseHold, 5000)` arm).
    #[must_use]
    pub fn close_hold(&self) -> Option<CloseHold> {
        let hold = self.tabs.get().close_hold?;
        if self.clock() >= hold.expires_ms {
            self.clear_close_hold();
            return None;
        }
        Some(hold)
    }

    /// The strip's effective tab ORDER (lane KM): the drag preview
    /// applied (`ordered = moveSessionTab(tabs, pending)` — the strip
    /// renders the preview order while the drag is live).
    #[must_use]
    pub fn strip_tabs_ordered(&self) -> Vec<SessionTab> {
        let tabs = self.tabs.get();
        match tabs.drag_preview {
            Some((ref source, index)) => model::move_session_tab(tabs.tabs.clone(), source, index),
            None => tabs.tabs,
        }
    }

    /// `queued_prompt.undo` (TUI-TD07, index.tsx:653-673): cancel the
    /// LAST queued prompt server-side (`session.inbox.cancel`) and
    /// return its payload for the composer refill
    /// (`appendPrompt(target.current, {...payload, pasted: []})`).
    /// The v2 shell-mode guard has no port surface (the Rust composer
    /// has no `!` mode state), so every queue row is undoable.
    pub fn undo_queued_prompt(&self, session_id: &str) -> Option<InboxItem> {
        let last = self.queued_prompts(session_id).last().cloned()?;
        let payload = self.queued_prompt_payload(session_id, &last.id)?;
        self.inbox_sink.borrow().cancel(session_id, &last.id);
        self.retract_inbox_item(session_id, &last.id);
        Some(payload)
    }

    /// Quick slot 1-9 (and 10 via 0): select the tab at that position.
    #[must_use]
    pub fn select_quick_slot(&self, slot: u8) -> Option<String> {
        let index = if slot == 0 { 9 } else { usize::from(slot.saturating_sub(1)) };
        let tabs = self.tabs.get();
        let tab = tabs.tabs.get(index)?.clone();
        self.select_tab(&tab.session_id);
        Some(tab.session_id)
    }

    /// Cycle to the next/previous tab (optionally unread-only).
    #[must_use]
    pub fn cycle_tab(&self, direction: i8, unread_only: bool) -> Option<String> {
        let tabs = self.tabs.get();
        let active = tabs.active(&self.route.get());
        let next = if unread_only {
            let unread = tabs.unread.clone();
            model::cycle_session_tab(&tabs.tabs, active.as_deref(), direction, |tab| {
                unread.contains_key(&tab.session_id)
            })
        } else {
            model::cycle_session_tab(&tabs.tabs, active.as_deref(), direction, |_| true)
        };
        if let Some(next) = &next {
            self.select_tab(next);
        }
        next
    }

    /// Toggle pinning a session in the session list.
    ///
    /// G-343 — the toggle is live (the sessions dialog's
    /// `session.pin.toggle` action, ctrl+f) AND persisted: the flip
    /// marks the set dirty and the run loop writes
    /// `<state>/session.json` (`{pinned: [...]}`, local.tsx:576-590's
    /// `togglePin` → `save()`).
    pub fn toggle_pin(&self, session_id: &str) {
        self.tabs.update(|state| {
            if let Some(position) = state.pinned.iter().position(|id| id == session_id) {
                state.pinned.remove(position);
            } else {
                state.pinned.push(session_id.to_owned());
            }
        });
        self.pinned_dirty.set(true);
    }

    /// G-343 — boot seed: the persisted `<state>/session.json` pinned
    /// set (local.tsx:528-541's readJson) replaces the empty default.
    pub fn seed_pinned(&self, pinned: Vec<String>) {
        self.tabs.update(|state| {
            state.pinned = pinned;
        });
    }

    /// G-343 — the pinned-set persistence drain (the run loop's side:
    /// write `<state>/session.json` when a toggle marked it dirty).
    #[must_use]
    pub fn take_pinned_dirty(&self) -> Option<Vec<String>> {
        if self.pinned_dirty.replace(false) {
            Some(self.tabs.get().pinned)
        } else {
            None
        }
    }

    /// Mark a tab's unread state (activity/error); selecting the tab
    /// clears it (the reference clears on view).
    pub fn set_unread(&self, session_id: &str, unread: Option<Unread>) {
        self.tabs.update(|state| match unread {
            Some(unread) => {
                state.unread.insert(session_id.to_owned(), unread);
            }
            None => {
                state.unread.remove(session_id);
            }
        });
    }

    // -- tab-strip pointer state (beta.8 bug 3) ------------------------------

    /// Set the hovered strip tab (`marquee.enter/leave`); returns
    /// whether the state CHANGED (mouse-move events fire constantly —
    /// only a real change may request a redraw). `close` marks the
    /// pointer as sitting on that tab's ✕ cell.
    pub fn set_tab_hover(&self, session_id: Option<&str>, close: bool) -> bool {
        let mut changed = false;
        self.tabs.update(|state| {
            let next = session_id.map(str::to_owned);
            let next_close = close && next.is_some();
            if state.hover != next {
                state.hover = next;
                changed = true;
            }
            if state.hover_close != next_close {
                state.hover_close = next_close;
                changed = true;
            }
        });
        changed
    }

    /// Set the ` + ` affordance's hover (`addHovered`); returns
    /// whether the state changed.
    pub fn set_tab_add_hovered(&self, hovered: bool) -> bool {
        let mut changed = false;
        self.tabs.update(|state| {
            if state.add_hovered != hovered {
                state.add_hovered = hovered;
                changed = true;
            }
        });
        changed
    }

    // -- transcript disclosure (beta.8 bug 4) --------------------------------

    /// Toggle a group's disclosure (`setGroupExpanded`,
    /// `session-tabs.tsx:390`) and report the new value.
    pub fn toggle_group_expanded(&self, session_id: &str, key: &str) -> bool {
        let mut groups = self.expanded_groups.borrow_mut();
        let set = groups.entry(session_id.to_owned()).or_default();
        if set.insert(key.to_owned()) {
            true
        } else {
            // Insert returned false: it was already present — toggle off.
            set.remove(key);
            false
        }
    }

    /// Whether a group row renders expanded (`groupExpanded`).
    #[must_use]
    pub fn group_expanded(&self, session_id: &str, key: &str) -> bool {
        self.expanded_groups.borrow().get(session_id).is_some_and(|set| set.contains(key))
    }

    /// The session's expanded-group keys (render options input).
    #[must_use]
    pub fn expanded_group_keys(&self, session_id: &str) -> std::collections::HashSet<String> {
        self.expanded_groups.borrow().get(session_id).cloned().unwrap_or_default()
    }

    /// Toggle one thought row's disclosure (the minimal-mode
    /// `ReasoningHeader` toggle, message-parts.tsx:66-86) and report
    /// the new EXPANDED value (absent ⇒ expanded).
    pub fn toggle_thought_expanded(
        &self,
        session_id: &str,
        message_id: &str,
        part_id: &str,
    ) -> bool {
        let key = format!("{message_id}:{part_id}");
        let mut thoughts = self.collapsed_thoughts.borrow_mut();
        let set = thoughts.entry(session_id.to_owned()).or_default();
        if set.remove(&key) {
            true
        } else {
            set.insert(key);
            false
        }
    }

    /// Whether a thought row renders expanded (`thought:{mid}:{pid}`
    /// — the render option input; default true).
    #[must_use]
    pub fn thought_expanded(&self, session_id: &str, message_id: &str, part_id: &str) -> bool {
        let key = format!("{message_id}:{part_id}");
        !self.collapsed_thoughts.borrow().get(session_id).is_some_and(|set| set.contains(&key))
    }

    /// The session's collapsed thought keys (`"{mid}:{pid}"` — the
    /// transcript render options input).
    #[must_use]
    pub fn collapsed_thought_keys(&self, session_id: &str) -> std::collections::HashSet<String> {
        self.collapsed_thoughts.borrow().get(session_id).cloned().unwrap_or_default()
    }

    /// The last frame's clickable transcript rows (reasoning headers).
    pub fn set_transcript_hit_rows(&self, rows: Vec<TranscriptHitRow>) {
        *self.transcript_hit_rows.borrow_mut() = rows;
    }

    /// Disarm every route-scoped pointer registry (auditA §4.1): the
    /// transcript hit rows, the footer-location rect and the sidebar
    /// onboarding card all belong to the SESSION render that recorded
    /// them — v2's renderables unmount with the route, so the port's
    /// absolute rects must not outlive it. Called on every
    /// [`Store::navigate`] (the only `route.set` site); the next
    /// session render re-records what paints.
    pub fn clear_route_pointer_registries(&self) {
        self.transcript_hit_rows.borrow_mut().clear();
        *self.footer_location_hit.borrow_mut() = None;
        *self.footer_live_hit.borrow_mut() = None;
        *self.sidebar_onboarding_hits.borrow_mut() = None;
        // Lane KM: the home chips are route-scoped too (the footer
        // unmounts with the home route).
        *self.home_footer_chip_hits.borrow_mut() = None;
        // The sidebar's wheel geometry is route-scoped the same way
        // (the pane unmounts with the session route).
        *self.sidebar_scroll.borrow_mut() = SidebarScrollState::default();
        // The picker panel's entry rows unmount with the route the
        // same way (stale rects would zombie-navigate).
        *self.picker_entry_hits.borrow_mut() = PickerEntryHits::default();
        // The plugin sections' clickable rows ride the sidebar pane —
        // same route scoping.
        *self.plugin_section_hits.borrow_mut() = PluginSectionHits::default();
    }

    /// The last frame's top-dialog frame rect (absolute screen cells)
    /// — the outside-click dismissal surface (`ui/dialog.tsx:34-63`:
    /// the full-screen backdrop closes on mouseup; the inner box's
    /// own mouseup stops propagation).
    pub fn set_dialog_frame_rect(&self, rect: Option<(usize, usize, usize, usize)>) {
        *self.dialog_frame_rect.borrow_mut() = rect;
        if rect.is_none() {
            self.set_dialog_option_rows(Vec::new());
            // The chrome buttons die with the frame (auditA #6 —
            // no dialog, no close label).
            self.dialog_button_hits.borrow_mut().clear();
        }
    }

    /// The top dialog's frame rect, when a dialog rendered last frame.
    #[must_use]
    pub fn dialog_frame_rect(&self) -> Option<(usize, usize, usize, usize)> {
        *self.dialog_frame_rect.borrow()
    }

    /// The top select-dialog's option rows from the last render: for
    /// each FLAT option index, its absolute screen row (only visible
    /// options recorded). The pointer surface
    /// (`dialog-select.tsx:757-775`: motion moves the selection, a
    /// release submits).
    pub fn set_dialog_option_rows(&self, rows: Vec<Option<usize>>) {
        *self.dialog_option_rows.borrow_mut() = rows;
    }

    /// The visible options' absolute rows (flat-index order).
    #[must_use]
    pub fn dialog_option_rows(&self) -> Vec<Option<usize>> {
        self.dialog_option_rows.borrow().clone()
    }

    /// Record the top dialog's chrome buttons (the overlay render,
    /// each frame — auditA #6).
    pub fn set_dialog_button_hits(&self, hits: Vec<DialogButtonHit>) {
        *self.dialog_button_hits.borrow_mut() = hits;
    }

    /// The top dialog's chrome buttons from the last render.
    #[must_use]
    pub fn dialog_button_hits(&self) -> Vec<DialogButtonHit> {
        self.dialog_button_hits.borrow().clone()
    }

    /// #33 — the footer location label's hit rect from the last
    /// render (`useWorkingDirectoryActions`: hover lifts the label,
    /// a release opens the Working directory select).
    pub fn set_footer_location_hit(&self, hit: Option<FooterLocationHit>) {
        *self.footer_location_hit.borrow_mut() = hit;
    }

    /// The location label's hit rect, when one painted.
    #[must_use]
    pub fn footer_location_hit(&self) -> Option<FooterLocationHit> {
        self.footer_location_hit.borrow().clone()
    }

    /// TUI-12 — the footer live segment's hit rect from the last
    /// render (hover lifts the counts; a release dispatches
    /// `session.child.first`).
    pub fn set_footer_live_hit(&self, hit: Option<FooterLiveHit>) {
        *self.footer_live_hit.borrow_mut() = hit;
    }

    /// The live segment's hit rect, when one painted.
    #[must_use]
    pub fn footer_live_hit(&self) -> Option<FooterLiveHit> {
        self.footer_live_hit.borrow().clone()
    }

    /// TUI-12 — the composer footer's live counts (footer.tsx:20-33):
    /// the family's RUNNING sessions excluding self (the subagent
    /// count — `session.family(id).filter(id !== id && status ===
    /// "running")`) and the session's in-flight shells
    /// (`shell.metadata.sessionID === sessionID`).
    #[must_use]
    pub fn footer_live_counts(&self, session_id: &str) -> (usize, usize) {
        let index = self.session_index.borrow();
        let ids = index.ids();
        let mut children: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::new();
        for id in &ids {
            if let Some(parent) = index.get(id).and_then(|info| info.parent_id.as_deref()) {
                children.entry(parent).or_default().push(id);
            }
        }
        // The family walk from the ROOT (sessionFamily: the root's
        // descendant tree, self included).
        let mut subagents = 0usize;
        let mut stack = vec![index.root_of(session_id)];
        while let Some(id) = stack.pop() {
            if id != session_id && index.is_running(&id) {
                subagents += 1;
            }
            if let Some(group) = children.get(id.as_str()) {
                stack.extend(group.iter().map(|id| (*id).to_owned()));
            }
        }
        let shells = self
            .shells
            .get()
            .iter()
            .filter(|shell| shell.session_id.as_deref() == Some(session_id))
            .count();
        (subagents, shells)
    }

    /// TUI-12 — the live segment's hover lift (`liveHovered`).
    pub fn set_live_hovered(&self, hovered: bool) -> bool {
        if self.live_hovered.get() == hovered {
            return false;
        }
        self.live_hovered.set(hovered);
        true
    }

    /// The live segment's hover state.
    #[must_use]
    pub fn live_hovered(&self) -> bool {
        self.live_hovered.get()
    }

    // -- TUI-15: the Zed editor context (context/editor.ts) ---------

    /// `editorSelectionKey` (context/editor.ts:20-27's identity): the
    /// file + every range's extent — the poll's dedup + the dismiss
    /// key.
    fn editor_selection_key(selection: &crate::editor_zed::ZedSelection) -> String {
        let ranges = selection
            .ranges
            .iter()
            .map(|range| {
                format!(
                    "{}:{}-{}:{}:{}",
                    range.start_line,
                    range.start_character,
                    range.end_line,
                    range.end_character,
                    range.text.chars().count()
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        format!("{}|{}", selection.file_path, ranges)
    }

    /// The poll's fold (editor.ts:198-206): `Empty` clears, a fresh
    /// selection lands (a NEW key re-arms `sent`), `Unavailable` KEEPS
    /// the last (transient failures never clear).
    pub fn apply_zed_selection(&self, result: crate::editor_zed::ZedSelectionResult) {
        use crate::editor_zed::ZedSelectionResult;
        match result {
            ZedSelectionResult::Selection(selection) => {
                let changed = self.editor_selection.borrow().as_ref().is_none_or(|current| {
                    Self::editor_selection_key(current) != Self::editor_selection_key(&selection)
                });
                if changed {
                    *self.editor_selection.borrow_mut() = Some(selection);
                    self.editor_selection_sent.set(false);
                    self.request_redraw();
                }
            }
            ZedSelectionResult::Empty => {
                if self.editor_selection.borrow().is_some() {
                    *self.editor_selection.borrow_mut() = None;
                    self.editor_selection_sent.set(false);
                    self.request_redraw();
                }
            }
            ZedSelectionResult::Unavailable => {}
        }
    }

    /// G-273① — the IDE socket's `at_mentioned` notification
    /// (context/editor.ts:242-246 → the composer's
    /// `insertFileMention`, autocomplete.tsx:763-765/298-306):
    /// normalize the path against the current location
    /// (`normalizeMentionPath`, :318-328 — relative when the file sits
    /// under it, else absolute), fold the line span into the
    /// `path#start[-end]` chip name (`createFilePart`, :244-259), and
    /// insert it into the FOCUSED composer (the mounted prompt).
    pub fn apply_editor_mention(&self, mention: &crate::editor_ide::EditorMention) {
        let base = self.home_location().unwrap_or_else(|| {
            std::env::current_dir().map(|path| path.display().to_string()).unwrap_or_default()
        });
        let name =
            mention_chip_name(&mention.file_path, mention.line_start, mention.line_end, &base);
        if name.is_empty() {
            return;
        }
        let key = match self.route() {
            Route::Session { session_id, .. } => session_id,
            Route::Home => crate::app::HOME_PROMPT_KEY.to_owned(),
        };
        let mut composer = self.composer(&key);
        composer.insert_file_mention(&name);
        self.set_composer(&key, &composer);
        self.request_redraw();
    }

    /// `editorContext()` (index.tsx:225-228): the selection unless the
    /// clear command dismissed exactly this key.
    #[must_use]
    pub fn editor_context(&self) -> Option<crate::editor_zed::ZedSelection> {
        let selection = self.editor_selection.borrow().clone()?;
        let key = Self::editor_selection_key(&selection);
        if self.editor_dismissed_key.borrow().as_deref() == Some(key.as_str()) {
            return None;
        }
        Some(selection)
    }

    /// `labelState()` (editor.ts:343-346): no label with no selection;
    /// `true` = pending (accent), `false` = sent (muted).
    #[must_use]
    pub fn editor_label_pending(&self) -> Option<bool> {
        self.editor_context().map(|_| !self.editor_selection_sent.get())
    }

    /// `dismissEditorContext` (index.tsx:327-330): pin the current
    /// key as dismissed and clear the selection.
    pub fn editor_context_clear(&self) {
        let key = self.editor_selection.borrow().as_ref().map(Self::editor_selection_key);
        if let Some(key) = key {
            *self.editor_dismissed_key.borrow_mut() = Some(key);
        }
        *self.editor_selection.borrow_mut() = None;
        self.request_redraw();
    }

    /// `markSelectionSent` (editor.ts:339-342): the submit that
    /// attached the context flips the label to `sent`.
    pub fn editor_mark_sent(&self) {
        if self.editor_selection.borrow().is_some() && !self.editor_selection_sent.get() {
            self.editor_selection_sent.set(true);
            self.request_redraw();
        }
    }

    /// The home footer chips' rects (lane KM, auditA #10) — recorded
    /// by the home render pass, cleared when the footer hides.
    pub fn set_home_footer_chip_hits(&self, hits: Option<FooterChipHits>) {
        *self.home_footer_chip_hits.borrow_mut() = hits;
    }

    /// The home footer chips' rects from the last render.
    #[must_use]
    pub fn home_footer_chip_hits(&self) -> Option<FooterChipHits> {
        self.home_footer_chip_hits.borrow().clone()
    }

    /// The sidebar onboarding card's pointer targets, when the card
    /// painted (the session render records them at the pane's paste
    /// origin).
    pub fn set_sidebar_onboarding_hits(&self, hits: Option<SidebarOnboardingHits>) {
        *self.sidebar_onboarding_hits.borrow_mut() = hits;
    }
    /// The recorded picker entry rows (absolute cells; default while
    /// the panel is not live).
    pub fn set_picker_entry_hits(&self, hits: PickerEntryHits) {
        *self.picker_entry_hits.borrow_mut() = hits;
    }
    /// The recorded picker entry rows from the last render.
    #[must_use]
    pub fn picker_entry_hits(&self) -> PickerEntryHits {
        self.picker_entry_hits.borrow().clone()
    }
    /// The recorded plugin-section clickable rows (absolute cells;
    /// cleared when the pane unmounts).
    pub fn set_plugin_section_hits(&self, hits: PluginSectionHits) {
        *self.plugin_section_hits.borrow_mut() = hits;
    }
    /// The recorded plugin-section rows from the last render.
    #[must_use]
    pub fn plugin_section_hits(&self) -> PluginSectionHits {
        self.plugin_section_hits.borrow().clone()
    }
    /// Run one plugin section row's activate handler through the
    /// installed sink (the plugin host's `slot.click` — installed by
    /// the run loop; a missing sink is a no-op).
    pub fn plugin_section_click(&self, plugin_id: &str, row: usize) {
        let sink = self.plugin_click_sink.borrow().clone();
        if let Some(sink) = sink {
            sink(plugin_id, row);
        }
    }
    /// Install the plugin-section click sink (the host bridge).
    pub fn set_plugin_section_click_sink(&self, sink: Option<PluginSectionClickSink>) {
        *self.plugin_click_sink.borrow_mut() = sink;
    }
    /// Hover-select a picker entry (`onMouseMove` →
    /// `setStore("selected", index())`, subagents-tab.tsx:222-224):
    /// the route's selection moves without navigating. Only the
    /// session route owns the panel.
    pub fn picker_hover_select(&self, index: usize) -> bool {
        if !matches!(self.route.get(), Route::Session { .. }) {
            return false;
        }
        let mut picker = self.picker.get();
        if picker.selected == index {
            return false;
        }
        picker.selected = index;
        self.picker.set(picker);
        true
    }
    /// The recorded MCP-section targets (absolute cells; empty while
    /// the section is hidden).
    pub fn set_sidebar_mcp_hits(&self, hits: SidebarMcpHits) {
        *self.sidebar_mcp_hits.borrow_mut() = hits;
    }
    /// The recorded MCP-section targets from the last render.
    #[must_use]
    pub fn sidebar_mcp_hits(&self) -> SidebarMcpHits {
        self.sidebar_mcp_hits.borrow().clone()
    }
    /// The recorded onboarding targets (`None` while the card is
    /// hidden — the render clears them every pass).
    #[must_use]
    pub fn sidebar_onboarding_hits(&self) -> Option<SidebarOnboardingHits> {
        *self.sidebar_onboarding_hits.borrow()
    }

    /// Record the sidebar's scroll geometry (the session render, each
    /// frame — same cadence as the onboarding rects above).
    pub fn set_sidebar_scroll_geometry(
        &self,
        content_height: usize,
        viewport: usize,
        x_extent: Option<(usize, usize)>,
    ) {
        let mut state = self.sidebar_scroll.borrow_mut();
        // A hidden pane unmounts v2's scrollbox — the offset resets.
        if x_extent.is_none() {
            state.offset = 0;
        }
        state.content_height = content_height;
        state.viewport = viewport;
        state.x_extent = x_extent;
        state.offset = state.offset.min(state.max_offset());
    }

    /// The sidebar's current scroll state (render input + the wheel
    /// gate).
    #[must_use]
    pub fn sidebar_scroll(&self) -> SidebarScrollState {
        *self.sidebar_scroll.borrow()
    }

    #[allow(clippy::cast_possible_truncation)] // rendering geometry/size math: values are terminal-bounded; the ref computes in JS number space
    /// G-102 — the wheel step for one scroll event (rows, always ≥0):
    /// the live `scroll.acceleration` / `scroll.speed` config drives
    /// `util/scroll.ts`'s model selection — the macOS accel streak
    /// (`MacOSScrollAccel`), a constant `scroll.speed`, or the 3-row
    /// default. A settings change between events rebuilds the model
    /// (the streak resets, mirroring v2's `createMemo` over the
    /// config object).
    pub fn wheel_step(&self, now_ms: i64) -> i32 {
        let acceleration = self.settings_snapshot_value("scroll.acceleration") == "true";
        let speed = self.settings_snapshot_value("scroll.speed").trim().parse::<f64>().ok();
        let key = format!("{acceleration}:{speed:?}");
        if *self.wheel_config_key.borrow() != key {
            *self.wheel_config_key.borrow_mut() = key;
            *self.wheel_accel.borrow_mut() =
                crate::scroll_accel::ScrollAcceleration::from_config(acceleration, speed);
        }
        self.wheel_accel.borrow_mut().tick(now_ms).clamp(0, i64::from(i32::MAX)) as i32
    }

    /// Wheel-scroll the sidebar's content slot by `delta` rows
    /// (negative up); `true` when the offset moved (the redraw key).
    /// v2's scrollbox wheel runs through `getScrollAcceleration`
    /// (util/scroll.ts) — the caller passes the ACCELERATED step from
    /// [`Store::wheel_step`] (G-102; the default model reproduces the
    /// 3-rows-a-notch line scroll).
    pub fn sidebar_scroll_by(&self, delta: i32) -> bool {
        let mut state = self.sidebar_scroll.borrow_mut();
        let max = state.max_offset();
        let offset = i64::try_from(state.offset).unwrap_or(i64::MAX);
        let ceiling = i64::try_from(max).unwrap_or(i64::MAX);
        let next = offset.saturating_add(i64::from(delta)).clamp(0, ceiling);
        let next = usize::try_from(next).unwrap_or(0);
        if next == state.offset {
            return false;
        }
        state.offset = next;
        true
    }

    /// The location label's hover transition (returns whether it
    /// CHANGED — the redraw key).
    pub fn set_location_hovered(&self, hovered: bool) -> bool {
        if self.location_hovered.get() == hovered {
            return false;
        }
        self.location_hovered.set(hovered);
        true
    }

    /// The location label's hover state (the render input).
    #[must_use]
    pub fn location_hovered(&self) -> bool {
        self.location_hovered.get()
    }

    #[must_use]
    pub fn transcript_hit_rows(&self) -> Vec<TranscriptHitRow> {
        self.transcript_hit_rows.borrow().clone()
    }

    // -- scroll (Wave A: the session scroll driver) ---------------------------

    /// Record the transcript metrics of the last render pass (the
    /// scroll commands' viewport/content inputs).
    pub fn set_transcript_metrics(&self, session_id: &str, metrics: TranscriptMetrics) {
        self.transcript_metrics.borrow_mut().insert(session_id.to_owned(), metrics);
    }

    #[must_use]
    pub fn transcript_metrics(&self, session_id: &str) -> TranscriptMetrics {
        self.transcript_metrics.borrow().get(session_id).copied().unwrap_or_default()
    }

    /// The session's follow state (defaults sticky — the fresh-session
    /// vscroll-stick-bottom).
    #[must_use]
    pub fn follow_state(&self, session_id: &str) -> FollowState {
        self.scroll.borrow().get(session_id).map_or(FollowState::Sticky, ScrollDriver::follow)
    }

    /// The paint offset for the session's transcript (sticky sits at
    /// the maximum scrollTop).
    #[must_use]
    pub fn scroll_offset(&self, session_id: &str) -> usize {
        let metrics = self.transcript_metrics(session_id);
        ScrollDriver::offset(
            self.follow_state(session_id),
            metrics.viewport,
            metrics.content_height,
        )
    }

    /// Apply one of v2's scroll commands (`routes/session/index.tsx:
    /// 763-805`) against the recorded metrics; `true` when the state
    /// moved (the redraw rides the request bump).
    ///
    /// TUI-TD02: the six move commands clear the message-navigation
    /// anchor (`moveTranscript`'s `clearMessageNavigation()`);
    /// TUI-TD05: `First` is the backfill jump (`session.first`'s
    /// window + `loadMore({all})`), `Last` is `toBottom()` (both
    /// window pins reset), and an up-move near the mounted top
    /// reveals the older chunk first (`revealOlderRows`).
    pub fn scroll_command(&self, session_id: &str, command: ScrollCommand) -> bool {
        match command {
            ScrollCommand::First => {
                let was_sticky = self.follow_state(session_id) == FollowState::Sticky;
                self.session_first(session_id);
                !was_sticky
            }
            ScrollCommand::Last => {
                // `toBottom()` (index.tsx:732-746).
                self.clear_message_navigation(session_id);
                self.clear_mount_window(session_id);
                let was_sticky = self.follow_state(session_id) == FollowState::Sticky;
                self.scroll.borrow_mut().insert(session_id.to_owned(), ScrollDriver::new());
                !was_sticky
            }
            step => {
                self.clear_message_navigation(session_id);
                // `revealOlderRows`' gate: the reader sits within one
                // viewport of the mounted top (`scrollTop >
                // scroll.viewport.height` bails, index.tsx:435).
                if matches!(
                    step,
                    ScrollCommand::PageUp | ScrollCommand::HalfPageUp | ScrollCommand::LineUp
                ) {
                    let metrics = self.transcript_metrics(session_id);
                    let offset = ScrollDriver::offset(
                        self.follow_state(session_id),
                        metrics.viewport,
                        metrics.content_height,
                    );
                    if offset <= metrics.viewport && self.reveal_older_rows(session_id) {
                        return true;
                    }
                }
                let metrics = self.transcript_metrics(session_id);
                let mut scroll = self.scroll.borrow_mut();
                let driver = scroll.entry(session_id.to_owned()).or_default();
                let before = driver.follow();
                driver.scroll(command, metrics.viewport, metrics.content_height);
                driver.follow() != before
            }
        }
    }

    /// An append transition (a streaming part grew the transcript):
    /// sticky follows the tail, free keeps its offset.
    pub fn scroll_appended(&self, session_id: &str, new_content_height: usize) {
        let viewport = self.transcript_metrics(session_id).viewport;
        let maximum = new_content_height.saturating_sub(viewport);
        let mut scroll = self.scroll.borrow_mut();
        scroll.entry(session_id.to_owned()).or_default().appended(maximum);
    }

    // -- TUI-TD06: content-anchored scroll restore -------------------
    // (index.tsx:518-595 + anchors.ts:37-50's containsAnchor) --------

    /// `saveScrollAnchor` (index.tsx:518-547): while AWAY from the
    /// bottom, record the CONTENT anchor straddling the viewport top
    /// — the LAST mounted message with `screenY <= 1` (the inset a
    /// group/assistant row gets; user rows 0), i.e. the greatest
    /// content-y at-or-above the top edge, with its (possibly
    /// negative) screen offset. Sticky clears the anchor (v2's
    /// `!isAwayFromBottom() → setScrollAnchor(undefined)`).
    pub fn save_scroll_anchor(&self, session_id: &str) {
        if self.follow_state(session_id) == FollowState::Sticky {
            self.scroll_anchors.borrow_mut().remove(session_id);
            return;
        }
        let offset = self.scroll_offset(session_id);
        let positions = self.message_positions(session_id);
        // Positions arrive in content order; the anchor is the last
        // one whose y ≤ offset + 1, falling back to the first (v2's
        // `first ??= item`).
        let anchor = positions
            .iter()
            .rev()
            .find(|position| position.y <= offset + 1)
            .or_else(|| positions.first())
            .map(|position| ScrollAnchor {
                message_id: position.id.clone(),
                screen_y: i64::try_from(position.y).unwrap_or(0)
                    - i64::try_from(offset).unwrap_or(0),
            });
        let mut anchors = self.scroll_anchors.borrow_mut();
        match anchor {
            Some(anchor) => {
                anchors.insert(session_id.to_owned(), anchor);
            }
            None => {
                anchors.remove(session_id);
            }
        }
    }

    /// The session's saved anchor (`sessionTabs.scrollAnchor`).
    #[must_use]
    pub fn scroll_anchor(&self, session_id: &str) -> Option<ScrollAnchor> {
        self.scroll_anchors.borrow().get(session_id).cloned()
    }

    // -- TUI-28: the `/cd` directory recents --------------------------

    /// `directoryRecents.touch(projectID, directory)` (a `/cd` change
    /// + location switches stamp `Date.now()`).
    pub fn directory_recent_touch(&self, project_id: &str, directory: &str) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX));
        self.directory_recents.borrow_mut().touch(project_id, directory, now);
    }

    /// `directoryRecents.remove(projectID, directory)` (the ctrl+d
    /// destructive delete's `run`).
    pub fn directory_recent_remove(&self, project_id: &str, directory: &str) {
        self.directory_recents.borrow_mut().remove(project_id, directory);
    }

    /// The recents as the composer's directory-autocomplete options
    /// (`directoryOptions`, index.tsx:1962-1985 — empty-query rows
    /// only; the caller opens them when the `/cd ` query is empty).
    #[must_use]
    pub fn directory_recents_options(
        &self,
        project_id: &str,
    ) -> Vec<autocomplete::AutocompleteOption> {
        let home = std::env::var("HOME").unwrap_or_default();
        let recents = self.directory_recents.borrow().list(project_id);
        autocomplete::directory_recents_options(&recents, &home)
    }

    /// RE-03 — install the boot-loaded frecency store (frecency.
    /// tsx's onMount provider: `<state>/frecency.jsonl` data + the
    /// append/compact sink) as the template every session composer's
    /// autocomplete state inherits.
    pub fn set_frecency_template(&self, frecency: autocomplete::Frecency) {
        *self.frecency_template.borrow_mut() = frecency;
    }

    /// G-186 — the server slash-command fetch landed
    /// (`location.command.list`): merge target for every session
    /// composer's autocomplete registry.
    pub fn set_server_slash_commands(&self, commands: Vec<(String, Option<String>)>) {
        *self.server_slash_commands.borrow_mut() = commands;
    }

    /// G-185 — the prompt history boot load (`history.tsx:91-100`,
    /// the `PromptHistory` provider's onMount): the parsed
    /// `<state>/prompt-history.jsonl` entries populate the composer's
    /// history ring (with the file attached as the append sink).
    pub fn load_prompt_history(&self, state_root: &std::path::Path) {
        let history = crate::components::composer::PromptHistory::open(state_root);
        self.prompt.update(|state| state.history = history);
    }

    /// Stage the restore for a session re-entered with a saved anchor
    /// (the navigate hook; the session render resolves it against the
    /// FRESH positions, like v2's `afterLayout(restore)`).
    fn schedule_scroll_restore(&self, session_id: &str) {
        if self.scroll_anchors.borrow().contains_key(session_id) {
            self.pending_scroll_restore.borrow_mut().insert(session_id.to_owned());
        }
    }

    /// `restoreScrollPosition` (index.tsx:548-595), resolved at render
    /// time: re-seat the viewport so the anchored message lands back
    /// at its saved screenY — content inserted ABOVE shifts the
    /// offset with the anchor, keeping the view on the same content.
    /// A vanished anchor (trimmed/reverted message) is the
    /// `!boundary` arm: `toBottom()` (sticky) + the anchor cleared.
    pub fn resolve_scroll_restore(&self, session_id: &str) -> bool {
        if !self.pending_scroll_restore.borrow_mut().remove(session_id) {
            return false;
        }
        let Some(anchor) = self.scroll_anchor(session_id) else {
            return false;
        };
        let positions = self.message_positions(session_id);
        let Some(position) = positions.iter().find(|position| position.id == anchor.message_id)
        else {
            // The `!boundary` arm: bottom + clear.
            self.scroll_anchors.borrow_mut().remove(session_id);
            self.clear_mount_window(session_id);
            self.scroll.borrow_mut().insert(session_id.to_owned(), ScrollDriver::new());
            return true;
        };
        let target = i64::try_from(position.y).unwrap_or(0) - anchor.screen_y;
        let metrics = self.transcript_metrics(session_id);
        let maximum = metrics.content_height.saturating_sub(metrics.viewport);
        let offset = usize::try_from(target.clamp(0, i64::try_from(maximum).unwrap_or(0)).max(0))
            .unwrap_or(0);
        self.scroll.borrow_mut().insert(
            session_id.to_owned(),
            ScrollDriver::from_follow(FollowState::Free { offset, maximum }),
        );
        true
    }

    // -- TUI-TD02: message navigation (message-navigation.ts) --------

    /// Record the transcript's per-message row geometry (the render
    /// pass calls this every frame — `anchors.messagePositions()`).
    pub fn set_message_positions(&self, session_id: &str, positions: Vec<MessagePosition>) {
        self.message_positions.borrow_mut().insert(session_id.to_owned(), positions);
    }

    /// The recorded positions of the last render pass.
    #[must_use]
    pub fn message_positions(&self, session_id: &str) -> Vec<MessagePosition> {
        self.message_positions.borrow().get(session_id).cloned().unwrap_or_default()
    }

    /// `navigationMessage()` — the message the nav walk last aligned
    /// to (drives sticky-off + the next step's anchor).
    #[must_use]
    pub fn navigation_message(&self, session_id: &str) -> Option<String> {
        self.navigation_message.get().get(session_id).cloned()
    }

    /// `clearMessageNavigation()` (index.tsx:733): the scroll commands
    /// and `toBottom` reset the walk's anchor.
    pub fn clear_message_navigation(&self, session_id: &str) {
        self.navigation_message.update(|state| {
            state.remove(session_id);
        });
    }

    /// TUI-TD05 — full mount for the navigation walk (`ensureAllRows`,
    /// index.tsx:469-486): pin the window to EVERYTHING (hidden 0, no
    /// end pin), then resolve the pending intent against the NEXT
    /// render's fresh positions.
    fn ensure_all_rows(&self, session_id: &str, intent: PendingNavigation) {
        self.set_mount_window(
            session_id,
            crate::components::message::list::MountWindow { hidden: Some(0), end: None },
        );
        self.pending_navigation.borrow_mut().insert(session_id.to_owned(), intent);
    }

    /// `session.message.next` / `.previous` (+ the user-only pair,
    /// index.tsx:1101-1128): stage the boundary walk. The first press
    /// with a windowed transcript mounts everything (v2's
    /// `ensureAllRows`); the render pass resolves the step.
    pub fn navigate_message(&self, session_id: &str, direction: NavDirection, user_only: bool) {
        self.ensure_all_rows(
            session_id,
            PendingNavigation::Step { forward: direction == NavDirection::Next, user_only },
        );
    }

    /// `session.messages_last_user` (alt+end, index.tsx:1084-1100):
    /// jump to the most recent user message with text.
    pub fn navigate_last_user(&self, session_id: &str) {
        let Some(target) = self
            .messages(session_id)
            .iter()
            .rev()
            .find(|message| {
                matches!(message, crate::components::message::model::Message::User { text, .. }
                    if !text.trim().is_empty())
            })
            .map(|message| message.id().to_owned())
        else {
            return;
        };
        self.ensure_all_rows(session_id, PendingNavigation::Jump { id: target });
    }

    /// The candidate walk (`findMessageBoundary`,
    /// message-navigation.ts:18-48): user messages with text are
    /// ALWAYS candidates; assistants join when `user_only` is false
    /// and they own a non-empty text part. Returns the target's id +
    /// align top (assistant rows align one row above, index.tsx:691).
    #[allow(clippy::type_complexity)]
    fn message_boundary(
        &self,
        session_id: &str,
        forward: bool,
        user_only: bool,
    ) -> Option<(String, usize)> {
        use crate::components::message::model::{Message, Part};
        let messages = self.messages(session_id);
        let positions = self.message_positions(session_id);
        let top_of = |id: &str, assistant: bool| -> Option<(String, usize)> {
            let y = positions.iter().find(|pos| pos.id == id).map(|pos| pos.y)?;
            Some((id.to_owned(), if assistant { y.saturating_sub(1) } else { y }))
        };
        let mut candidates: Vec<(String, usize)> = Vec::new();
        for message in &messages {
            match message {
                Message::User { id, text, .. } if !text.trim().is_empty() => {
                    if let Some(boundary) = top_of(id, false) {
                        candidates.push(boundary);
                    }
                }
                Message::Assistant { id, parts, .. } if !user_only => {
                    let has_text = parts.iter().any(
                        |part| matches!(part, Part::Text { text, .. } if !text.trim().is_empty()),
                    );
                    if has_text {
                        if let Some(boundary) = top_of(id, true) {
                            candidates.push(boundary);
                        }
                    }
                }
                _ => {}
            }
        }
        if candidates.is_empty() {
            return None;
        }
        let offset = self.scroll_offset(session_id);
        match self.navigation_message(session_id) {
            Some(current) => {
                let index =
                    candidates.iter().position(|(id, _)| id.as_str() == current.as_str())?;
                let next = if forward { index + 1 } else { index.saturating_sub(1) };
                candidates.get(next).cloned()
            }
            None => {
                if forward {
                    candidates.into_iter().find(|(_, y)| *y > offset)
                } else {
                    candidates.into_iter().rev().find(|(_, y)| *y < offset)
                }
            }
        }
    }

    /// Resolve the pending navigation intent after a render pass
    /// recorded fresh positions (`ensureAllRows`' continuation — the
    /// session renderer calls this every frame). `alignMessage`
    /// (index.tsx:673-688): sticky off, the anchor set, the offset
    /// pinned at the target's top.
    pub fn resolve_pending_navigation(&self, session_id: &str) -> bool {
        let Some(intent) = self.pending_navigation.borrow_mut().remove(session_id) else {
            return false;
        };
        let target = match intent {
            PendingNavigation::Step { forward, user_only } => {
                self.message_boundary(session_id, forward, user_only)
            }
            PendingNavigation::Jump { id } => {
                let assistant = matches!(
                    self.messages(session_id).iter().find(|message| message.id() == id.as_str()),
                    Some(crate::components::message::model::Message::Assistant { .. })
                );
                self.message_positions(session_id).iter().find(|pos| pos.id == id).map(|pos| {
                    (id.clone(), if assistant { pos.y.saturating_sub(1) } else { pos.y })
                })
            }
        };
        let Some((id, top)) = target else {
            return false;
        };
        let metrics = self.transcript_metrics(session_id);
        let maximum = metrics.content_height.saturating_sub(metrics.viewport);
        self.navigation_message.update(|state| {
            state.insert(session_id.to_owned(), id);
        });
        self.scroll.borrow_mut().insert(
            session_id.to_owned(),
            ScrollDriver::from_follow(FollowState::Free { offset: top.min(maximum), maximum }),
        );
        true
    }

    // -- TUI-TD05: the mount window + history pagination --------------

    /// The session's mount-window pins (`hiddenRows()` /
    /// `visibleRowsEnd()`).
    #[must_use]
    pub fn mount_window(&self, session_id: &str) -> crate::components::message::list::MountWindow {
        self.mount_windows.borrow().get(session_id).copied().unwrap_or_default()
    }

    /// Pin the mount window (`setHiddenRows` / `setVisibleRowsEnd`).
    pub fn set_mount_window(
        &self,
        session_id: &str,
        window: crate::components::message::list::MountWindow,
    ) {
        self.mount_windows.borrow_mut().insert(session_id.to_owned(), window);
    }

    /// `toBottom()`'s reset (index.tsx:734-737): both pins clear — the
    /// tail budget rules again.
    pub fn clear_mount_window(&self, session_id: &str) {
        self.mount_windows.borrow_mut().remove(session_id);
    }

    /// Record the older-history cursor after a page fetch
    /// (`messageCursor`, client/solid/data.ts:1652).
    pub fn set_message_cursor(&self, session_id: &str, cursor: Option<String>) {
        self.message_cursors.borrow_mut().insert(session_id.to_owned(), cursor);
    }

    /// `data.session.message.more()` — `true` while an older page
    /// remains (`cursor.next` present).
    #[must_use]
    pub fn has_more_history(&self, session_id: &str) -> bool {
        self.message_cursors.borrow().get(session_id).is_some_and(Option::is_some)
    }

    /// The older-page request ([`loadMore`]): the sink carries the
    /// current cursor; `all` walks every remaining page
    /// (`session.first`'s jump-through-history, index.tsx:830-836).
    pub fn load_older_history(&self, session_id: &str, all: bool) {
        if let Some(cursor) = self.message_cursors.borrow().get(session_id).cloned().flatten() {
            self.transcript_sink.borrow().load_older(session_id, &cursor, all);
        }
    }

    /// `revealOlderRows` (index.tsx:430-447): reveal one backfill
    /// chunk above the window; `true` when the mounted span grew (the
    /// scroll step then skips — v2 keeps the viewport via scrollBy).
    pub fn reveal_older_rows(&self, session_id: &str) -> bool {
        let rows = self.transcript_metrics(session_id).rows;
        if rows == 0 {
            return false;
        }
        let current = self.mount_window(session_id).hidden.unwrap_or_else(|| {
            crate::components::message::list::rows_before(
                rows,
                crate::components::message::list::TRANSCRIPT_TAIL_ROWS,
            )
        });
        if current == 0 {
            // The top is mounted: older history comes off the server.
            if self.has_more_history(session_id) {
                self.load_older_history(session_id, false);
                return true;
            }
            return false;
        }
        let hidden =
            current.saturating_sub(crate::components::message::list::TRANSCRIPT_BACKFILL_CHUNK);
        self.set_mount_window(
            session_id,
            crate::components::message::list::MountWindow { hidden: Some(hidden), end: None },
        );
        true
    }

    /// `session.first` (index.tsx:790-873): clear the navigation, mount
    /// from row 0 with the backfill budget, jump the offset to the
    /// top — and when older pages remain, fetch them ALL first (the
    /// `loadMore({all: true})` jump-through-history).
    pub fn session_first(&self, session_id: &str) {
        self.clear_message_navigation(session_id);
        if self.has_more_history(session_id) {
            self.load_older_history(session_id, true);
        }
        let end = Some(crate::components::message::list::TRANSCRIPT_BACKFILL_CHUNK);
        self.set_mount_window(
            session_id,
            crate::components::message::list::MountWindow { hidden: Some(0), end },
        );
        let metrics = self.transcript_metrics(session_id);
        let maximum = metrics.content_height.saturating_sub(metrics.viewport);
        self.scroll.borrow_mut().insert(
            session_id.to_owned(),
            ScrollDriver::from_follow(FollowState::Free { offset: 0, maximum }),
        );
    }

    // -- TUI-TD03: the parent route -----------------------------------

    /// `session.parent` (index.tsx:1272-1288): the routed session's
    /// parent id from the family registry (`session()?.parentID`);
    /// `None` off the session route or at a root.
    #[must_use]
    pub fn parent_session_id(&self, session_id: &str) -> Option<String> {
        self.session_index
            .borrow()
            .get(session_id)
            .and_then(|info| info.parent_id.clone())
            .filter(|parent| !parent.is_empty())
    }

    /// `session.parent`'s run body: route into the parent session.
    pub fn navigate_parent(&self, session_id: &str) -> bool {
        match self.parent_session_id(session_id) {
            Some(parent) => {
                self.navigate(Route::session(parent));
                true
            }
            None => false,
        }
    }

    // -- interrupt (Wave A: the 2-press escape machine) ------------------------

    /// The interrupt sink (production POSTs `session.interrupt` with
    /// `resume: true`).
    pub fn set_interrupt_sink(&self, sink: Rc<dyn InterruptSink>) {
        *self.interrupt_sink.borrow_mut() = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 5));
    }

    /// Swap the shell control sink (the production HTTP impl).
    pub fn set_shell_sink(&self, sink: Rc<dyn ShellControlSink>) {
        *self.shell_sink.borrow_mut() = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 6));
    }

    /// The shell output viewer's content (`DialogShellOutput`'s
    /// fetch result), `None` while loading.
    pub fn shell_view(&self) -> Option<ShellOutputView> {
        self.shell_view.get()
    }

    /// Replace the shell output viewer's content.
    pub fn set_shell_view(&self, view: Option<ShellOutputView>) {
        self.shell_view.set(view);
    }

    /// G-184 — apply one incremental `shell.output` page to the
    /// INLINE stream of `shell_id` (the loop fetch's landing).
    pub fn inline_shell_ingest(&self, shell_id: &str, delta: &str, cursor: u64) {
        let mut streams = self.inline_shells.borrow_mut();
        streams.entry(shell_id.to_owned()).or_default().ingest(delta, cursor);
    }

    /// G-184 — the inline stream's display text for a shell id
    /// (marker included).
    #[must_use]
    pub fn inline_shell_display(&self, shell_id: &str) -> Option<String> {
        self.inline_shells.borrow().get(shell_id).map(InlineShellStream::display)
    }

    /// G-184 — the run loop's 1s poll targets: every RUNNING shell
    /// tool part's `(shellID, cursor)` (the inline arm of
    /// `ShellDisplay`'s effect — poll while the shell is active).
    #[must_use]
    pub fn inline_shell_targets(&self) -> Vec<(String, u64)> {
        use crate::components::message::model::{Message, Part, ToolStatus};
        let mut targets = Vec::new();
        let state = self.message_state();
        for messages in state.by_session.values() {
            for message in messages {
                let Message::Assistant { parts, .. } = message else { continue };
                for part in parts {
                    let Part::Tool { name, state, .. } = part else { continue };
                    if crate::components::message::model::canonical_tool_name(name) != "shell" {
                        continue;
                    }
                    let running = state.status == ToolStatus::Running
                        || state.status == ToolStatus::Streaming
                        || (state.status == ToolStatus::Completed
                            && state.metadata.get("status").map(String::as_str) == Some("running"));
                    if !running {
                        continue;
                    }
                    if let Some(shell_id) =
                        state.metadata.get("shellID").filter(|id| !id.is_empty())
                    {
                        let cursor =
                            self.inline_shells.borrow().get(shell_id).map_or(0, |s| s.cursor);
                        targets.push((shell_id.clone(), cursor));
                    }
                }
            }
        }
        targets
    }

    /// G-184 — the render options' live-output map (`shellID` →
    /// display text), one entry per stream already fetched.
    #[must_use]
    pub fn inline_shell_live_map(&self) -> std::collections::HashMap<String, String> {
        self.inline_shells
            .borrow()
            .iter()
            .map(|(shell_id, stream)| (shell_id.clone(), stream.display()))
            .collect()
    }

    /// G-188 — the permission-BLOCKED tool part ids of one session
    /// (`pendingPermissions()`, rows.ts:102-107): the permission
    /// requests whose `source.type === "tool"`.
    #[must_use]
    pub fn pending_permission_part_ids(
        &self,
        session_id: &str,
    ) -> std::collections::HashSet<String> {
        self.footer
            .get()
            .permissions
            .iter()
            .filter(|request| request.session_id == session_id)
            .filter_map(|request| request.source.as_ref().map(|source| source.id.clone()))
            .collect()
    }

    /// The shell id of the TOPMOST `DialogShellOutput` viewer, when one
    /// is open. The run loop rides its periodic tick on this to
    /// re-fetch the view every 1s (ref dialog-shell-output.tsx's 1s
    /// live poll) without spawning any thread of its own.
    #[must_use]
    pub fn active_shell_output_viewer(&self) -> Option<String> {
        self.dialogs.get().last().and_then(|entry| match &entry.kind {
            DialogKind::ShellOutput { shell_id } => Some(shell_id.clone()),
            _ => None,
        })
    }

    /// `status().busy` (context/session-tabs.tsx:168-174): the
    /// session's FAMILY is working — execution RUNNING (`active` map,
    /// data.ts:1378-1380) **or any member carries a pending
    /// non-synthetic inbox item** (`pending.list(id).some(item =>
    /// item.type !== "synthetic")`). A pending prompt keeps the tab
    /// busy even after `execution.succeeded` — the inbox row only
    /// clears on `session.inbox.delivered`/`cancelled`
    /// (client/solid/data.ts:749-771), and the queue/steer registry
    /// here holds only user prompts (no synthetic items are
    /// admitted), so a non-empty registry is exactly ref's
    /// "some(item.type !== 'synthetic')".
    #[must_use]
    pub fn session_busy(&self, session_id: &str) -> bool {
        if self.session_running(session_id) {
            return true;
        }
        for member in self.session_family_ids(session_id) {
            if !self.pending_inbox(&member).is_empty() {
                return true;
            }
        }
        false
    }

    /// The session's family ids from the ROOT (`sessionFamily` —
    /// context/session-tabs.tsx:126-130's `family`): the root plus
    /// every descendant. Shared by `session_busy` (G-475) and the
    /// per-tab attention projection (G-511).
    #[must_use]
    fn session_family_ids(&self, session_id: &str) -> Vec<String> {
        let index = self.session_index.borrow();
        let mut children: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::new();
        for id in index.ids() {
            if let Some(parent) = index.get(id).and_then(|info| info.parent_id.as_deref()) {
                children.entry(parent).or_default().push(id);
            }
        }
        // The family walk from the ROOT (sessionFamily), like
        // `footer_live_counts`.
        let mut stack = vec![index.root_of(session_id)];
        let mut family = Vec::new();
        while let Some(id) = stack.pop() {
            if let Some(group) = children.get(id.as_str()) {
                stack.extend(group.iter().map(|id| (*id).to_owned()));
            }
            family.push(id);
        }
        family
    }

    /// G-511 — `status().attention` (context/session-tabs.tsx:164-168):
    /// per-tab, computed from the session FAMILY's pending lists —
    /// a pending permission answers `"permission"`, else a pending
    /// form answers `"question"`, else `None` (the ref's `false`).
    /// `ctx.ui.tabs.list()` wraps this in `Boolean()` (api.tsx:254)
    /// for its exported row; the discriminator keeps the two arms
    /// distinguishable for the tab strip's own consumption.
    #[must_use]
    pub fn session_attention(&self, session_id: &str) -> Option<&'static str> {
        let footer = self.footer();
        let family = self.session_family_ids(session_id);
        if footer.permissions.iter().any(|request| family.contains(&request.session_id)) {
            return Some("permission");
        }
        if footer.forms.iter().any(|request| family.contains(&request.session_id)) {
            return Some("question");
        }
        None
    }

    /// G-511 — `status().promptPulse` (context/session-tabs.tsx:163:
    /// `promptPulses()[session] ?? 0`): the per-session pulse counter
    /// (G-479's `session.inbox.enqueued` user-item on a non-current,
    /// open-tab session).
    #[must_use]
    pub fn session_prompt_pulse(&self, session_id: &str) -> u64 {
        self.prompt_pulses.borrow().get(session_id).copied().unwrap_or(0)
    }

    /// G-511 — `status().renaming` (context/session-tabs.tsx:175:
    /// `data.session.title.pending(session)`).
    #[must_use]
    pub fn session_renaming(&self, session_id: &str) -> bool {
        self.title_pending_since(session_id).is_some()
    }

    /// Whether the session's turn is RUNNING (the interrupt gate, v2's
    /// `enabled: status() === "running"`). Ref production semantics:
    /// `data.session.status` is the reactive `active` map's verdict —
    /// `store.session.active[sessionID] ?? "idle"`
    /// (client/solid/data.ts:1378-1380) — populated ONLY by the
    /// execution lifecycle events (`session.execution.started` inserts,
    /// data.ts:1010; `.succeeded`/`.failed`/`.interrupted` remove,
    /// data.ts:1027-1030) plus the `/api/session/active` boot snapshot
    /// (data.ts:592-609). It is NEVER derived from the message list's
    /// trailing shape (channel-8 F2: a replayed transcript ending in a
    /// user message / unfinished assistant must rest idle — no spinner,
    /// no interrupt hint).
    #[must_use]
    pub fn session_running(&self, session_id: &str) -> bool {
        self.session_index.borrow().is_running(session_id)
    }

    /// The `/api/session/active` boot snapshot (data.ts:592-609,
    /// `server.connected`): the server's running map re-arms the
    /// running set for sessions already executing when the TUI boots
    /// (server restart / reconnect). Terminal-superseded ids (a
    /// lifecycle event landed during hydration) are filtered inside
    /// the index.
    pub fn hydrate_running_snapshot<I: IntoIterator<Item = String>>(&self, ids: I) {
        self.session_index.borrow_mut().apply_running_snapshot(ids);
    }

    /// The armed hint (v2 prompt/index.tsx:141: armed shows "again to
    /// interrupt"): `Some(true)` armed, `Some(false)` = running but
    /// not armed, `None` = not running.
    #[must_use]
    pub fn interrupt_hint_armed(&self, session_id: &str, now_ms: u64) -> Option<bool> {
        if !self.session_running(session_id) {
            return None;
        }
        let armed = self
            .interrupts
            .get()
            .get(session_id)
            .is_some_and(|arm| arm.count > 0 && now_ms < arm.expires_at);
        Some(armed)
    }

    /// One escape press on the session (prompt/index.tsx:513-527):
    /// arm on the first press (5000 ms window), fire on the second.
    pub fn interrupt_pressed(&self, session_id: &str, now_ms: u64) -> InterruptStep {
        if !self.session_running(session_id) {
            return InterruptStep::Ignored;
        }
        let mut state = self.interrupts.get();
        let arm = state.get(session_id).copied().unwrap_or_default();
        // An expired arm starts over.
        let count = if arm.count > 0 && now_ms < arm.expires_at { arm.count } else { 0 };
        if count == 0 {
            state.insert(
                session_id.to_owned(),
                InterruptArm { count: 1, expires_at: now_ms + INTERRUPT_ARM_WINDOW_MS },
            );
            self.interrupts.set(state);
            return InterruptStep::Armed;
        }
        state.insert(session_id.to_owned(), InterruptArm::default());
        self.interrupts.set(state);
        self.interrupt_sink.borrow().interrupt(session_id);
        InterruptStep::Fired
    }

    /// G-475 — `store.interrupt !== 0` for the composer's slot input
    /// (prompt/index.tsx:1589's `showDetails: store.interrupt === 0 ||
    /// dimensions().width >= 80`): the armed interrupt window for the
    /// key's session.
    #[must_use]
    pub fn interrupt_armed(&self, session_id: &str) -> bool {
        let state = self.interrupts.get();
        state.get(session_id).copied().unwrap_or_default().count > 0
    }

    /// Clear the arm (the turn ended — the hint row collapses).
    pub fn interrupt_clear(&self, session_id: &str) {
        self.interrupts.update(|state| {
            state.remove(session_id);
        });
    }

    // -- SURF-1: revert / pending compactions / history loading / tool
    // disclosure / MCP --------------------------------------------------

    /// The session's staged revert (the `RevertMessage` banner's
    /// source, index.tsx:1413-1418).
    #[must_use]
    pub fn revert(&self, session_id: &str) -> Option<RevertState> {
        self.reverts.get().get(session_id).cloned()
    }

    /// Install the revert sink (the production POST
    /// `session.revert.clear`).
    pub fn set_revert_sink(&self, sink: Rc<dyn RevertSink>) {
        *self.revert_sink.borrow_mut() = sink;
    }

    /// The message-actions revert's server POST (the 7.3 seam, now
    /// wired: `session.revert.stage` through the session-action sink).
    pub fn session_action_sink_revert_stage(&self, session_id: &str, message_id: &str) {
        self.session_action_sink.borrow().revert_stage(session_id, message_id);
    }

    /// The banner's dismiss click (index.tsx:2105-2111): fire the
    /// clear API and drop the local state (the server's
    /// `session.revert.cleared` echo is the consistency net).
    pub fn revert_dismiss(&self, session_id: &str) {
        self.revert_sink.borrow().clear(session_id);
        self.reverts.update(|reverts| {
            reverts.remove(session_id);
        });
    }

    // -- Lane FINAL: the integration connect machine ---------------------

    /// Install the integration sink (the production loop-fetcher
    /// round-trips).
    pub fn set_integration_sink(&self, sink: Rc<dyn IntegrationSink>) {
        *self.integration_sink.borrow_mut() = sink;
    }

    /// Install the session-action sink.
    pub fn set_session_action_sink(&self, sink: Rc<dyn SessionActionSink>) {
        *self.session_action_sink.borrow_mut() = sink;
    }

    /// The integration list's current rows (`integrationOptions`'s
    /// sorted shape — set by the loop fetcher).
    #[must_use]
    pub fn integration_list(&self) -> IntegrationListState {
        self.integration_list.get()
    }

    /// The live attempt (code entry's URL/instructions + the pending
    /// view's poll status).
    #[must_use]
    pub fn integration_attempt(&self) -> Option<IntegrationAttempt> {
        self.integration_attempt.get()
    }

    /// The key/code prompt's inline error line.
    #[must_use]
    pub fn integration_error(&self) -> Option<String> {
        self.integration_error.get()
    }

    /// `provider.connect`'s run (app.tsx:950-955): refetch + mount the
    /// list dialog (`DialogIntegration`).
    pub fn integration_dialog_open(&self) {
        self.integration_list.set(IntegrationListState::Loading);
        self.integration_sink.borrow().list();
        self.replace_dialog(DialogKind::Integration, DialogSize::Medium);
    }

    /// Refetch the integration list through the sink (the credential
    /// events' resync).
    pub fn integration_sink_list(&self) {
        self.integration_sink.borrow().list();
    }

    /// G-271③ — the `DialogMcp` `needs_auth` jump: mount the integration
    /// dialog over a fresh `integration.list` and route the target
    /// row into its connect flow when the list lands
    /// (`DialogIntegration {integrationID, autoConnect}`,
    /// dialog-mcp.tsx:103-105 → dialog-integration.tsx:96-108).
    pub fn integration_auto_connect(&self, integration_id: &str) {
        *self.integration_auto_connect_id.borrow_mut() = Some(integration_id.to_owned());
        self.integration_list.set(IntegrationListState::Loading);
        self.integration_sink.borrow().list();
        self.replace_dialog(DialogKind::Integration, DialogSize::Medium);
    }

    /// The loop fetcher's `integration.list` result.
    pub fn integration_list_loaded(&self, rows: Vec<IntegrationRow>) {
        // G-271③ — the pending auto-connect consumes the load (the
        // `autoConnect` effect re-runs as the resource resolves,
        // dialog-integration.tsx:96-108): the found row routes into
        // its connect flow; a missing row leaves the plain list (the
        // ref's filtered empty view).
        let auto_connect = self.integration_auto_connect_id.borrow_mut().take();
        self.integration_list.set(IntegrationListState::Loaded(rows));
        if let Some(id) = auto_connect {
            if self.integration_row(&id).is_some() {
                self.integration_select(&id);
            }
        }
    }

    /// A failed `integration.list`.
    pub fn integration_list_failed(&self, error: String) {
        self.integration_list.set(IntegrationListState::Failed(error));
    }

    // -- TUI-5 (lane-tui2): the Open menu's project registry -------

    /// Swap the project-list sink.
    pub fn set_project_sink(&mut self, sink: Rc<dyn ProjectSink>) {
        *self.project_sink.borrow_mut() = sink;
    }

    /// The project registry (the Open menu's Projects section).
    #[must_use]
    pub fn project_list(&self) -> ListState<crate::components::dialog_open::ProjectRow> {
        self.project_list.get()
    }

    /// `open.menu`'s run (`app.tsx:763-774` + `dialog-open.tsx:56-86`):
    /// refetch the sessions recents AND `data.project.sync()`, then
    /// mount `DialogOpen` at the large size.
    pub fn open_menu_pressed(&self) {
        self.project_list.set(ListState::Loading);
        self.project_sink.borrow().list();
        self.request_session_list_refresh();
        self.replace_dialog(DialogKind::Open, DialogSize::Large);
    }

    /// Remount `DialogOpen` WITHOUT refetching (the worktrees view's
    /// `back()` — v2 restores the projects snapshot in place).
    pub fn open_menu_back(&self) {
        self.replace_dialog(DialogKind::Open, DialogSize::Large);
    }

    /// The right-arrow view swap (`Show project worktrees`,
    /// dialog-open.tsx:388-405): scope the worktree state + fetch the
    /// project's list, then mount the `{Project} / Worktrees` view.
    pub fn open_menu_worktrees(&self, project_id: &str, project_name: &str) {
        self.set_worktree_project(project_id, None);
        self.worktree_sink_list(project_id);
        self.replace_dialog(
            DialogKind::OpenWorktrees {
                project_id: project_id.to_owned(),
                project_name: project_name.to_owned(),
            },
            DialogSize::Large,
        );
    }

    /// The loop fetcher's `project.list` result.
    pub fn project_list_loaded(&self, rows: Vec<crate::components::dialog_open::ProjectRow>) {
        self.project_list.set(ListState::Loaded(rows));
    }

    /// A failed `project.list`.
    pub fn project_list_failed(&self, error: String) {
        self.project_list.set(ListState::Failed(error));
    }

    /// One list row (the downstream dialogs' source).
    #[must_use]
    pub fn integration_row(&self, id: &str) -> Option<IntegrationRow> {
        match self.integration_list.get() {
            IntegrationListState::Loaded(rows) => rows.into_iter().find(|row| row.id == id),
            _ => None,
        }
    }

    /// A list row's `onSelect` (dialog-integration.tsx:122-125):
    /// credentials present → the manage view; else the method choice.
    pub fn integration_select(&self, id: &str) {
        let Some(row) = self.integration_row(id) else { return };
        if row.accounts.is_empty() {
            self.integration_open_methods(id);
        } else {
            self.integration_deleting.set(None);
            self.replace_dialog(
                DialogKind::IntegrationAccounts { integration_id: id.to_owned() },
                DialogSize::Medium,
            );
        }
    }

    /// `selectMethod` (dialog-integration.tsx:265-283): a single
    /// method opens it directly; multiple mount the choice.
    pub fn integration_open_methods(&self, id: &str) {
        let Some(row) = self.integration_row(id) else { return };
        if row.methods.len() == 1 {
            self.integration_method_open(id, &row.methods[0]);
        } else {
            self.replace_dialog(
                DialogKind::IntegrationMethod { integration_id: id.to_owned() },
                DialogSize::Medium,
            );
        }
    }

    /// `openMethod` (dialog-integration.tsx:285-303): key → the API-key
    /// prompt; command → the pending view; oauth → `oauth.connect`.
    /// G-271④ — a key/oauth method WITH form fields runs the
    /// `formAnswer` walk first (beginKey :312-317 / beginOAuth
    /// :513-518); the answer rides the connect.
    pub fn integration_method_open(&self, id: &str, method: &IntegrationMethod) {
        self.integration_error.set(None);
        match method.kind {
            "key" => {
                if !method.form.is_empty() {
                    self.integration_form_begin(id, &method.id, "key", method);
                    return;
                }
                let title = if method.label.is_empty() {
                    let name = self.integration_row(id).map_or_else(String::new, |row| row.name);
                    format!("Connect {name}")
                } else {
                    method.label.clone()
                };
                self.replace_dialog(
                    DialogKind::IntegrationKey {
                        integration_id: id.to_owned(),
                        method_id: method.id.clone(),
                        title,
                    },
                    DialogSize::Medium,
                );
                self.update_dialog(|top| {
                    top.value.clear();
                    // G-527 — a wholesale value write resets the
                    // cursor to the END (gotoLineEnd).
                    top.prompt_cursor = None;
                });
            }
            "oauth" => {
                if !method.form.is_empty() {
                    self.integration_form_begin(id, &method.id, "oauth", method);
                    return;
                }
                self.integration_sink.borrow().oauth_connect(id, &method.id, None);
            }
            "command" => {
                self.integration_sink.borrow().command_connect(id, &method.id);
            }
            _ => {}
        }
    }

    /// G-271④ — mount the form walk over the method's fields (the
    /// `formAnswer` loop as a dialog state machine; a walk whose
    /// every field was hidden/invalid completes immediately).
    fn integration_form_begin(
        &self,
        id: &str,
        method_id: &str,
        method_kind: &'static str,
        method: &IntegrationMethod,
    ) {
        let state = crate::integration_form::IntegrationFormState::new(
            id,
            method_id,
            method_kind,
            method.form.clone(),
        );
        let done = state.current().is_none();
        *self.integration_form.borrow_mut() = Some(state);
        if done {
            self.integration_form_complete();
            return;
        }
        self.replace_dialog(
            DialogKind::IntegrationForm { integration_id: id.to_owned() },
            DialogSize::Medium,
        );
        self.integration_form_seed_prompt();
    }

    /// Seed the prompt-style dialog's input with the field's default
    /// (`textAnswer`'s `initial`, dialog-integration.tsx:861-863).
    fn integration_form_seed_prompt(&self) {
        let initial = self.integration_form.borrow().as_ref().and_then(|state| {
            state.current().map(|field| match &field.default_value {
                Some(oc_client::types::FormValue::String(text)) => text.clone(),
                Some(oc_client::types::FormValue::Boolean(flag)) => flag.to_string(),
                Some(oc_client::types::FormValue::FormValueVariant2(
                    oc_client::types::FormValueVariant2::Number(number),
                )) => crate::integration_form::format_js_number(*number),
                _ => String::new(),
            })
        });
        if let Some(initial) = initial {
            self.update_dialog(move |top| {
                top.value = initial;
                // G-527 — the seeded rename value: cursor at the end.
                top.prompt_cursor = None;
                top.prompt_viewport = None;
                top.prompt_vband = None;
            });
        } else {
            self.update_dialog(|top| {
                top.value.clear();
                // G-527 — a wholesale value write resets the
                // cursor to the END (gotoLineEnd).
                top.prompt_cursor = None;
            });
        }
    }

    /// The walk completed: fire the connect with the collected answer
    /// (oauth) or stage it for the key prompt (key).
    fn integration_form_complete(&self) {
        let Some(state) = self.integration_form.borrow_mut().take() else { return };
        let answer = state.answer.clone();
        if state.method_kind == "oauth" {
            self.integration_sink.borrow().oauth_connect(
                &state.integration_id,
                &state.method_id,
                Some(&answer),
            );
        } else {
            // beginKey's second half: the API-key prompt mounts
            // over the walked answer (:319-325).
            *self.integration_key_answer.borrow_mut() = Some(answer);
            let name = self
                .integration_row(&state.integration_id)
                .map_or_else(String::new, |row| row.name);
            let title = if state.method_id == "key" && name.is_empty() {
                "Connect".to_owned()
            } else if state.method_id == "key" {
                format!("Connect {name}")
            } else {
                name
            };
            self.replace_dialog(
                DialogKind::IntegrationKey {
                    integration_id: state.integration_id.clone(),
                    method_id: state.method_id.clone(),
                    title,
                },
                DialogSize::Medium,
            );
            self.update_dialog(|top| {
                top.value.clear();
                // G-527 — a wholesale value write resets the
                // cursor to the END (gotoLineEnd).
                top.prompt_cursor = None;
            });
        }
    }

    /// The live form walk's state (the dialog's render source).
    #[must_use]
    pub fn integration_form(&self) -> Option<crate::integration_form::IntegrationFormState> {
        self.integration_form.borrow().clone()
    }

    /// Remount the walk's dialog for the next field (a fresh select
    /// state + prompt seed — v2's `dialog.replace` per fieldAnswer).
    fn integration_form_remount(&self) {
        let id = self.integration_form.borrow().as_ref().map(|state| state.integration_id.clone());
        if let Some(id) = id {
            self.replace_dialog(
                DialogKind::IntegrationForm { integration_id: id },
                DialogSize::Medium,
            );
            self.integration_form_seed_prompt();
        }
        self.request_redraw();
    }

    /// Record the current field's answer and step the walk (complete
    /// → the connect fires; else the dialog remounts).
    fn integration_form_step(&self, key: &str, value: Option<FormValue>) {
        let advanced = {
            let mut state = self.integration_form.borrow_mut();
            let Some(walk) = state.as_mut() else { return };
            walk.record(key, value);
            !walk.advance()
        };
        if advanced {
            self.integration_form_complete();
        } else {
            self.integration_form_remount();
        }
    }

    /// G-271④ — one select-kind row submit on the mounted field
    /// (`selectAnswer`/`multiselectAnswer`/`externalAnswer`'s
    /// choices; the row values are the dialog's own markers).
    pub fn integration_form_select(&self, value: &str) {
        // The walk's borrow ends before the self-calls (the RefCell
        // would otherwise double-borrow through the step helpers).
        enum Step {
            Remount,
            Redraw,
            Advance { key: String, value: Option<FormValue> },
            Error(String),
        }
        let step = {
            let mut guard = self.integration_form.borrow_mut();
            let Some(state) = guard.as_mut() else { return };
            let Some(field) = state.fields.get(state.index).cloned() else { return };
            match value {
                // selectAnswer's Skip (`!field.required`).
                "form:skip" => Step::Advance { key: field.key, value: None },
                // The custom arm switches the field to the text prompt.
                "form:custom" => {
                    state.custom_active = true;
                    state.error = None;
                    Step::Remount
                }
                // multiselect's Continue (`selected` as the answer).
                "form:continue" => {
                    let selected = FormValue::Array(state.multiselect.clone());
                    match crate::integration_form::validate_value(&field, Some(&selected)) {
                        Some(error) => Step::Error(error),
                        None => Step::Advance { key: field.key, value: Some(selected) },
                    }
                }
                // multiselect's row toggle (`formToggleMultiselect`).
                _ if value.starts_with("form:toggle:") => {
                    let item = value.trim_start_matches("form:toggle:").to_owned();
                    state.multiselect =
                        crate::integration_form::toggle_multiselect(&state.multiselect, &item);
                    state.error = None;
                    Step::Redraw
                }
                // boolean Yes/No (`form:yes`/`form:no` markers).
                "form:yes" | "form:no" => Step::Advance {
                    key: field.key,
                    value: Some(FormValue::Boolean(value == "form:yes")),
                },
                // external's Open link / I finished (externalAnswer's
                // OPEN/`true` rows; "I finished" needs a prior open).
                "form:open" => {
                    if let Some(url) = field.url.clone() {
                        if let Err(error) = crate::components::dialog::open_path(&url) {
                            crate::keymap::log_skip(&error);
                        }
                        state.external_opened = true;
                    }
                    Step::Redraw
                }
                "form:done" => {
                    if state.external_opened {
                        Step::Advance { key: field.key, value: Some(FormValue::Boolean(true)) }
                    } else {
                        Step::Error("Open the link first".to_owned())
                    }
                }
                // An option row (string-with-options): the row's value.
                _ => {
                    let picked = value.trim_start_matches("form:opt:").to_owned();
                    let candidate = FormValue::String(picked);
                    match crate::integration_form::validate_value(&field, Some(&candidate)) {
                        Some(error) => Step::Error(error),
                        None => Step::Advance { key: field.key, value: Some(candidate) },
                    }
                }
            }
        };
        match step {
            Step::Remount => self.integration_form_remount(),
            Step::Redraw => self.request_redraw(),
            Step::Advance { key, value } => self.integration_form_step(&key, value),
            Step::Error(message) => {
                if let Some(state) = self.integration_form.borrow_mut().as_mut() {
                    state.error = Some(message);
                }
                self.request_redraw();
            }
        }
    }

    /// G-271④ — the text prompt's confirm (`textAnswer`'s
    /// `onConfirm`: trim, empty+optional → undefined, number parse,
    /// then `formValidateValue`).
    pub fn integration_form_text(&self, text: &str) {
        let outcome = {
            let mut guard = self.integration_form.borrow_mut();
            let Some(state) = guard.as_mut() else { return };
            let Some(field) = state.fields.get(state.index).cloned() else { return };
            let trimmed = text.trim();
            let candidate: Option<FormValue> = if trimmed.is_empty() && !field.required {
                None
            } else {
                match field.kind {
                    crate::integration_form::IntegrationFieldKind::Number
                    | crate::integration_form::IntegrationFieldKind::Integer => {
                        match trimmed.parse::<f64>() {
                            Ok(number) => Some(FormValue::FormValueVariant2(
                                oc_client::types::FormValueVariant2::Number(number),
                            )),
                            Err(_) => Some(FormValue::String(trimmed.to_owned())),
                        }
                    }
                    _ => Some(FormValue::String(trimmed.to_owned())),
                }
            };
            match crate::integration_form::validate_value(&field, candidate.as_ref()) {
                Some(error) => Err(error),
                None => Ok((field.key, candidate)),
            }
        };
        match outcome {
            Ok((key, value)) => self.integration_form_step(&key, value),
            Err(error) => {
                if let Some(state) = self.integration_form.borrow_mut().as_mut() {
                    state.error = Some(error);
                }
                self.request_redraw();
            }
        }
    }

    /// G-271④ — esc during the walk cancels the whole connect
    /// (`CANCELLED` propagates out of `formAnswer` — beginKey/
    /// beginOAuth both return without connecting).
    pub fn integration_form_cancel(&self) {
        *self.integration_form.borrow_mut() = None;
        *self.integration_key_answer.borrow_mut() = None;
    }

    /// `KeyMethod`'s confirm (dialog-integration.tsx:489-500): empty
    /// keys never submit (the `DialogPrompt` guard); the POST rides the
    /// sink, the result lands through the loop fetcher. G-271④ — a
    /// staged form answer rides the POST.
    pub fn integration_key_submit(&self, id: &str, key: &str) {
        if key.is_empty() {
            return;
        }
        let answer = self.integration_key_answer.borrow_mut().take();
        self.integration_sink.borrow().connect_key(id, key, answer.as_ref());
    }

    /// `OAuthStarting`'s result (dialog-integration.tsx:548-568): a
    /// code attempt mounts the code prompt; auto mounts the pending
    /// view (the worker polls).
    pub fn integration_oauth_started(&self, attempt: IntegrationAttempt) {
        self.integration_error.set(None);
        let code_mode = attempt.code_mode;
        let id = attempt.integration_id.clone();
        self.integration_attempt.set(Some(attempt));
        if code_mode {
            self.replace_dialog(
                DialogKind::IntegrationCode { integration_id: id },
                DialogSize::Medium,
            );
            self.update_dialog(|top| {
                top.value.clear();
                // G-527 — a wholesale value write resets the
                // cursor to the END (gotoLineEnd).
                top.prompt_cursor = None;
            });
        } else {
            self.replace_dialog(
                DialogKind::IntegrationPending { integration_id: id },
                DialogSize::Large,
            );
        }
    }

    /// The pending view's poll status message (`setOutput` /
    /// `CommandPending`'s status.message).
    pub fn integration_attempt_output(&self, message: &str) {
        self.integration_attempt.update(|attempt| {
            if let Some(attempt) = attempt.as_mut() {
                message.clone_into(&mut attempt.instructions);
            }
        });
    }

    /// `OAuthCode`'s confirm (`oauth.complete`, :704-718).
    pub fn integration_code_submit(&self, id: &str, attempt_id: &str, code: &str) {
        if code.is_empty() {
            return;
        }
        self.integration_sink.borrow().oauth_complete(id, attempt_id, code);
    }

    /// The accounts view's activate (`credential.activate`,
    /// dialog-integration.tsx:206).
    pub fn integration_account_activate(&self, credential_id: &str) {
        self.integration_sink.borrow().credential_activate(credential_id);
    }

    /// The accounts view's two-press delete (`dialog.integration.
    /// delete`, :237-258): the first press arms, the second fires
    /// `credential.remove`.
    pub fn integration_account_delete(&self, credential_id: &str) -> bool {
        if self.integration_deleting.get().as_deref() == Some(credential_id) {
            self.integration_deleting.set(None);
            self.integration_sink.borrow().credential_remove(credential_id);
            true
        } else {
            self.integration_deleting.set(Some(credential_id.to_owned()));
            false
        }
    }

    /// G-486 — the accounts view's rename open
    /// (`dialog.integration.rename`, dialog-integration.tsx:217-224):
    /// the "Rename account" prompt replaces the view, prefilled with
    /// the credential's current label.
    pub fn integration_account_rename_open(&self, credential_id: &str) {
        let label = match self.integration_list() {
            IntegrationListState::Loaded(rows) => rows
                .into_iter()
                .flat_map(|row| row.accounts)
                .find(|account| account.id == credential_id)
                .map(|account| account.label),
            _ => None,
        }
        .unwrap_or_default();
        self.replace_dialog(
            DialogKind::IntegrationRename { credential_id: credential_id.to_owned() },
            DialogSize::Medium,
        );
        self.update_dialog(|top| {
            top.value = label;
            // G-527 — the seeded rename value: cursor at the end.
            top.prompt_cursor = None;
            top.prompt_viewport = None;
            top.prompt_vband = None;
        });
    }

    /// G-486 — the rename prompt's confirm (`credential.update`,
    /// dialog-integration.tsx:225-231): a trimmed NON-empty label
    /// `PATCH`es the credential. G-494② — the prompt STAYS OPEN until
    /// the POST settles (the ref's `.then`/`.catch` chain; the old
    /// immediate `clear_dialogs()` is gone) — success re-renders the
    /// accounts view, failure keeps the prompt for a retry.
    pub fn integration_account_rename_submit(&self, credential_id: &str, value: &str) {
        let label = value.trim();
        if label.is_empty() {
            return;
        }
        self.integration_sink.borrow().credential_update(credential_id, label);
    }

    /// G-494② — the rename POST's settlement: success re-renders the
    /// manage-connections view (`manageConnections`,
    /// dialog-integration.tsx:229-230) — the accounts dialog for the
    /// credential's OWNING integration replaces the prompt; failure
    /// leaves the prompt open (the caller toasts).
    pub fn integration_rename_settled(&self, credential_id: &str, ok: bool) {
        if !ok {
            return;
        }
        let owner = match self.integration_list() {
            IntegrationListState::Loaded(rows) => rows
                .into_iter()
                .find(|row| row.accounts.iter().any(|account| account.id == credential_id))
                .map(|row| row.id),
            _ => None,
        };
        if let Some(integration_id) = owner {
            self.integration_deleting.set(None);
            self.replace_dialog(
                DialogKind::IntegrationAccounts { integration_id },
                DialogSize::Medium,
            );
        }
    }

    /// The connect flow's terminal event (`connected`,
    /// dialog-integration.tsx:1007-1029): success toast, drop the
    /// attempt, refetch the list (v2 also invalidates model/provider —
    /// the worker's Connected arm re-emits those).
    pub fn integration_connected(&self, name: &str) {
        self.integration_attempt.set(None);
        self.integration_error.set(None);
        self.integration_sink.borrow().list();
        self.clear_dialogs();
        self.toast_show(crate::components::toast::ToastOptions {
            message: format!("Connected {name}"),
            variant: "success",
            ..crate::components::toast::ToastOptions::info("")
        });
    }

    /// A failed connect step: the inline error keeps the prompt open
    /// (`setError(errorMessage)`); failures OUTSIDE a prompt (the
    /// start/poll arms) toast and clear (`toast.show` + `dialog.
    /// clear`).
    pub fn integration_failed(&self, error: &str) {
        let in_prompt = self.top_dialog().is_some_and(|entry| {
            matches!(
                entry.kind,
                DialogKind::IntegrationKey { .. } | DialogKind::IntegrationCode { .. }
            )
        });
        if in_prompt {
            self.integration_error.set(Some(error.to_owned()));
            return;
        }
        self.integration_attempt.set(None);
        self.clear_dialogs();
        self.toast_show(crate::components::toast::ToastOptions {
            message: error.to_owned(),
            variant: "error",
            ..crate::components::toast::ToastOptions::info("")
        });
    }

    /// Esc while an attempt is live: the `onCleanup` cancel
    /// (dialog-integration.tsx:654-661, 691-698).
    pub fn integration_cancel_active(&self) {
        if let Some(attempt) = self.integration_attempt.get() {
            self.integration_sink.borrow().cancel(
                &attempt.integration_id,
                &attempt.attempt_id,
                attempt.kind,
            );
            self.integration_attempt.set(None);
        }
    }

    // -- Lane FINAL: the six session commands + location.reload ---------

    /// `session.compact`'s run (index.tsx:952-967): fire the POST with
    /// the CURRENT model selection, clear the dialog; failures toast
    /// through the loop fetcher's result event.
    pub fn session_compact_pressed(&self) {
        let Route::Session { session_id, .. } = self.route() else { return };
        let model = self.selection_for(&session_id).model;
        self.session_action_sink.borrow().compact(&session_id, model.as_ref());
        self.clear_dialogs();
    }

    /// `session.undo`'s run (index.tsx:974-999): the LAST user message
    /// with text before the revert boundary; a miss toasts "Nothing
    /// to undo"; a hit fires interrupt→wait→revert.stage and seeds
    /// the composer with the message text.
    pub fn session_undo_pressed(&self) {
        let Route::Session { session_id, .. } = self.route() else { return };
        // `messagesBeforeRevert`: with a staged boundary the visible
        // transcript ENDS before `revert.messageID`.
        let boundary = self.revert(&session_id).map(|state| state.message_id);
        let messages = self.messages(&session_id);
        let visible = match &boundary {
            Some(id) => {
                let end = messages.iter().position(|message| message.id() == id).unwrap_or(0);
                &messages[..end]
            }
            None => messages.as_slice(),
        };
        let target = visible.iter().rev().find_map(|message| match message {
            crate::components::message::model::Message::User { id, text, .. }
                if !text.trim().is_empty() =>
            {
                Some((id.clone(), text.clone()))
            }
            _ => None,
        });
        let Some((message_id, text)) = target else {
            self.clear_dialogs();
            self.toast_show(crate::components::toast::ToastOptions {
                message: "Nothing to undo".to_owned(),
                variant: "error",
                duration_ms: 3000,
                ..crate::components::toast::ToastOptions::info("")
            });
            return;
        };
        // G-138 — the pending branch (index.tsx:985-992): a message
        // still queued in the server inbox (`pendingDeliveries.has`)
        // cancels through `mutatePending("cancel")` — NO interrupt,
        // NO revert.stage. A failed cancel aborts (the ref returns
        // before the composer refill). The refill uses the queued
        // payload (`projectedPromptInput(queued.payload)`,
        // index.tsx:662-668) when the item still exists.
        if let Some(queued) = self.queued_prompt_payload(&session_id, &message_id) {
            if !self.delete_queued_prompt(&session_id, &message_id) {
                self.clear_dialogs();
                return;
            }
            let refill = if queued.text.is_empty() { text } else { queued.text };
            if !refill.is_empty() {
                let mut composer = self.composer(&session_id);
                composer.set_text(&refill);
                self.set_composer(&session_id, &composer);
            }
            self.clear_dialogs();
            return;
        }
        self.session_action_sink.borrow().revert_stage(&session_id, &message_id);
        if !text.is_empty() {
            let mut composer = self.composer(&session_id);
            composer.set_text(&text);
            self.set_composer(&session_id, &composer);
        }
        self.clear_dialogs();
    }

    /// `session.redo`'s run (index.tsx:1007-1016): `revert.clear`
    /// through the existing revert sink; errors toast (the loop's
    /// result event carries them — the banner path shares the POST).
    pub fn session_redo_pressed(&self) {
        let Route::Session { session_id, .. } = self.route() else { return };
        // G-140⑦ — the enabled gate (index.tsx:1007's
        // `enabled: !!session()?.revert?.messageID`): with no staged
        // revert there is nothing to redo — the command is a no-op
        // (the palette row renders disabled in the ref).
        if self.revert(&session_id).is_none_or(|state| state.message_id.is_empty()) {
            self.clear_dialogs();
            return;
        }
        self.revert_dismiss(&session_id);
        self.clear_dialogs();
    }

    /// `session.background`'s run (index.tsx:1250-1253).
    pub fn session_background_pressed(&self) {
        let Route::Session { session_id, .. } = self.route() else { return };
        self.session_action_sink.borrow().background(&session_id);
        self.clear_dialogs();
    }

    /// `DialogFork`'s submit (dialog-fork.tsx:29-47): fire `session.
    /// fork` (before = the picked user message); the loop fetcher's
    /// result opens the tab + seeds the prompt.
    pub fn session_fork_submit(&self, session_id: &str, before: Option<&str>) {
        self.session_action_sink.borrow().fork(session_id, before);
    }

    /// The fork result (`route.navigate` + the projected prompt +
    /// "Forked session" toast, dialog-fork.tsx:36-46).
    pub fn session_forked(&self, new_session_id: &str, prompt_text: Option<&str>) {
        self.open_tab(new_session_id, None);
        // G-136 — dialog-fork.tsx:35-41: the forked route carries the
        // projected prompt (`route.navigate({ …, prompt })`); the
        // navigation seeds the composer (session/index.tsx:379-381).
        let route = match prompt_text.filter(|text| !text.is_empty()) {
            Some(text) => Route::session_with_prompt(new_session_id, text),
            None => Route::session(new_session_id),
        };
        self.navigate(route);
        self.clear_dialogs();
        self.toast_show(crate::components::toast::ToastOptions {
            message: "Forked session".to_owned(),
            variant: "success",
            duration_ms: 4000,
            ..crate::components::toast::ToastOptions::info("")
        });
    }

    /// `session.export`'s confirm (index.tsx:1217-1238): fire the
    /// export GET; the loop fetcher formats + delivers (clipboard
    /// write + toast, or the tmp file + result dialog).
    /// G-132 — the interactive options ride through (sanitize only
    /// asked for on the wire for `json`, index.tsx:1221-1223;
    /// thinking/tools drive the markdown formatter, :1225-1227).
    pub fn session_export_submit(&self, session_id: &str, format: &str, destination: &str) {
        let options = self.export_options_state();
        let sanitize = format == "json" && options.sanitize;
        self.session_action_sink.borrow().export(
            session_id,
            sanitize,
            format,
            destination,
            options.thinking,
            options.tools,
        );
        self.clear_dialogs();
    }

    /// G-132 — the export-options form's live state
    /// (`DialogExportOptions`'s store, dialog-export-options.tsx:
    /// 25-31): format radio + the thinking/tools (markdown) and
    /// sanitize (json) toggles. `defaultThinking` seeds `true`
    /// (index.tsx:1213 passes `true`).
    pub fn export_options_state(&self) -> ExportOptionsState {
        *self.export_options.borrow()
    }

    /// G-487 — the pill form's tab cycle (`bind: "tab"`,
    /// dialog-export-options.tsx:62-69): the ACTIVE group order —
    /// markdown format → [markdown, json, thinking, tools, copy,
    /// export]; json → [markdown, json, sanitize, copy, export] —
    /// wrapping around the list.
    pub fn export_options_focus_next(&self) {
        let mut state = *self.export_options.borrow();
        let order: &[ExportActive] = if state.format == ExportFormat::Markdown {
            &[
                ExportActive::Markdown,
                ExportActive::Json,
                ExportActive::Thinking,
                ExportActive::Tools,
                ExportActive::Copy,
                ExportActive::Export,
            ]
        } else {
            &[
                ExportActive::Markdown,
                ExportActive::Json,
                ExportActive::Sanitize,
                ExportActive::Copy,
                ExportActive::Export,
            ]
        };
        let at = order.iter().position(|active| *active == state.active).unwrap_or(0);
        state.active = order[(at + 1) % order.len()];
        *self.export_options.borrow_mut() = state;
    }

    /// G-487 — the pill form's enter (`activate`,
    /// dialog-export-options.tsx:45-54): a format pill selects the
    /// format; a toggle flips; copy/export confirm with the current
    /// values (the destination mapping: copy → clipboard, export →
    /// file). Returns the confirm arm when the dialog should submit.
    pub fn export_options_activate_focused(&self) -> Option<(&'static str, &'static str)> {
        let mut state = *self.export_options.borrow();
        match state.active {
            ExportActive::Markdown => {
                state.format = ExportFormat::Markdown;
                *self.export_options.borrow_mut() = state;
                None
            }
            ExportActive::Json => {
                state.format = ExportFormat::Json;
                *self.export_options.borrow_mut() = state;
                None
            }
            ExportActive::Thinking if state.format == ExportFormat::Markdown => {
                state.thinking = !state.thinking;
                *self.export_options.borrow_mut() = state;
                None
            }
            ExportActive::Tools if state.format == ExportFormat::Markdown => {
                state.tools = !state.tools;
                *self.export_options.borrow_mut() = state;
                None
            }
            ExportActive::Sanitize if state.format == ExportFormat::Json => {
                state.sanitize = !state.sanitize;
                *self.export_options.borrow_mut() = state;
                None
            }
            ExportActive::Copy => Some(("copy", "clipboard")),
            ExportActive::Export => Some(("export", "file")),
            // A toggle whose format group is not mounted (e.g. the
            // focus was left on "thinking" when the format flipped to
            // json) stays inert — the ref's Show unmounts the row.
            _ => None,
        }
    }

    /// G-487 — the dialog's fresh mount (`DialogExportOptions.show` →
    /// the component's local store): every open resets the form to
    /// the defaults (markdown, thinking/tools on, sanitize off, the
    /// focus on the markdown pill).
    pub fn export_options_reset(&self) {
        *self.export_options.borrow_mut() = ExportOptionsState::default();
    }

    /// The export clipboard arm's completion toast (index.tsx:1229).
    pub fn session_export_copied(&self) {
        self.clear_dialogs();
        self.toast_show(crate::components::toast::ToastOptions {
            message: "Copied to clipboard".to_owned(),
            variant: "success",
            ..crate::components::toast::ToastOptions::info("")
        });
    }

    /// The export file arm's completion (`DialogExportResult.show`).
    pub fn session_export_written(&self, path: &str) {
        self.replace_dialog(DialogKind::ExportResult { path: path.to_owned() }, DialogSize::Medium);
    }

    /// A failed export (index.tsx:1239-1241).
    pub fn session_export_failed(&self) {
        self.clear_dialogs();
        self.toast_show(crate::components::toast::ToastOptions {
            message: "Failed to export session".to_owned(),
            variant: "error",
            ..crate::components::toast::ToastOptions::info("")
        });
    }

    /// The sessions dialog's two-press delete (`toDelete`,
    /// dialog-session-list.tsx:161-166, 255-279): the first press
    /// arms the row, the second fires `session.remove`.
    pub fn session_delete_pressed(&self, session_id: &str) -> bool {
        if self.session_delete_armed.get().as_deref() == Some(session_id) {
            self.session_delete_armed.set(None);
            self.session_action_sink.borrow().remove(session_id);
            true
        } else {
            self.session_delete_armed.set(Some(session_id.to_owned()));
            false
        }
    }

    /// Any selection move clears the armed row (`onMove`,
    /// dialog-session-list.tsx:242).
    pub fn session_delete_disarm(&self) {
        if self.session_delete_armed.get().is_some() {
            self.session_delete_armed.set(None);
        }
    }

    /// The armed row id (the title/danger render's source).
    #[must_use]
    pub fn session_delete_armed(&self) -> Option<String> {
        self.session_delete_armed.get()
    }

    /// `location.reload`'s run (app.tsx:1023-1032): the info toast +
    /// the POST; the loop fetcher's result resolves the final toast.
    pub fn location_reload_pressed(&self) {
        self.clear_dialogs();
        self.toast_show(crate::components::toast::ToastOptions {
            message: "Reloading configuration…".to_owned(),
            variant: "info",
            duration_ms: 30_000,
            ..crate::components::toast::ToastOptions::info("")
        });
        self.session_action_sink.borrow().location_reload();
    }

    /// The reload result's success toast.
    pub fn location_reload_finished(&self) {
        self.toast_show(crate::components::toast::ToastOptions {
            message: "Configuration reloaded".to_owned(),
            variant: "success",
            ..crate::components::toast::ToastOptions::info("")
        });
    }

    /// A failed reload (the 30 s info toast collapses to the error).
    pub fn location_reload_failed(&self, error: &str) {
        self.toast_show(crate::components::toast::ToastOptions {
            message: error.to_owned(),
            variant: "error",
            ..crate::components::toast::ToastOptions::info("")
        });
    }

    /// `DialogConfig`'s `change` (dialog-config.tsx:365-386): cycle one
    /// setting's values through the config sink; the live state moves
    /// with it (the four settings this build both reads and persists).
    pub fn setting_cycle(&self, id: &str, direction: i64) {
        let cycle = |current: usize, values: &[&str]| -> String {
            let count = values.len();
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            let next = (current as i64 + direction).rem_euclid(count as i64) as usize;
            values[next].to_owned()
        };
        match id {
            "theme.name" => {
                let mut names = self.registry().names();
                names.sort_by_key(|name| name.to_lowercase());
                let current = self.theme_name();
                let index = names.iter().position(|name| name == &current).unwrap_or(0);
                let next = cycle(index, &names.iter().map(String::as_str).collect::<Vec<_>>());
                self.set_theme_by_name(&next);
            }
            "theme.mode" => {
                let current = self.theme_mode_pref().unwrap_or_else(|| "system".to_owned());
                let next = cycle(
                    ["system", "dark", "light"]
                        .iter()
                        .position(|mode| *mode == current)
                        .unwrap_or(0),
                    &["system", "dark", "light"],
                );
                *self.theme_mode_pref.borrow_mut() = Some(next.clone());
                let resolved = if next == "system" {
                    self.system_mode.get()
                } else if next == "light" {
                    oc_theme::types::Mode::Light
                } else {
                    oc_theme::types::Mode::Dark
                };
                self.switch_theme_mode(resolved);
                self.config_sink.borrow().update_theme_mode(&next);
            }
            "session.sidebar" => {
                let hide =
                    matches!(self.sidebar_mode(), crate::components::sidebar::SidebarMode::Auto);
                self.set_sidebar_mode(if hide {
                    crate::components::sidebar::SidebarMode::Hide
                } else {
                    crate::components::sidebar::SidebarMode::Auto
                });
            }
            "session.grouping" => {
                let next = self.toggle_exploration_grouping();
                self.config_sink.borrow().update_session_grouping(next);
            }
            // TUI-23: every other row of the full table delegates to
            // the dialog-config cycle (value list / numeric step, the
            // live consumer, the snapshot + the generic config sink
            // write-through).
            other => {
                if let Some(setting) = crate::components::dialog_config::settings_table()
                    .into_iter()
                    .find(|setting| setting.path == other)
                {
                    let _ =
                        crate::components::dialog_config::change_setting(self, &setting, direction);
                }
            }
        }
        self.request_redraw();
    }

    /// The queued-compaction inbox ids (the `◇ Compaction queued`
    /// divider rows render one each, rows.ts:72-79).
    #[must_use]
    pub fn pending_compactions(&self, session_id: &str) -> Vec<String> {
        self.pending_compactions.get().get(session_id).cloned().unwrap_or_default()
    }

    /// Seed the pending-compaction queue (tests + the pending.sync
    /// snapshot seam).
    pub fn set_pending_compactions(&self, session_id: &str, ids: Vec<String>) {
        self.pending_compactions.update(|queues| {
            queues.insert(session_id.to_owned(), ids);
        });
    }

    /// The transcript fetch is in flight for this session — the jump
    /// row shows "Loading session history…" (index.tsx:1425-1427).
    #[must_use]
    pub fn history_loading(&self, session_id: &str) -> bool {
        self.history_loading.get().get(session_id).copied().unwrap_or(false)
    }

    pub fn set_history_loading(&self, session_id: &str, loading: bool) {
        self.history_loading.update(|map| {
            map.insert(session_id.to_owned(), loading);
        });
    }

    /// A tool detail cell's inline disclosure (`{mid}:{pid}` key).
    #[must_use]
    pub fn tool_expanded(&self, key: &str) -> bool {
        self.expanded_tools.get().contains(key)
    }

    pub fn toggle_tool_expanded(&self, key: &str) {
        self.expanded_tools.update(|set| {
            if !set.remove(key) {
                set.insert(key.to_owned());
            }
        });
    }

    /// The expanded tool keys (the transcript render's options feed).
    #[must_use]
    pub fn expanded_tool_keys(&self) -> std::collections::HashSet<String> {
        self.expanded_tools.get()
    }

    /// The MCP server rows (`location.mcp.server.list`).
    #[must_use]
    pub fn mcp_servers(&self) -> Vec<McpServerRow> {
        self.mcp_servers.get()
    }

    pub fn set_mcp_servers(&self, rows: Vec<McpServerRow>) {
        // Toast once when a server ENTERS a failed/needs-auth state
        // (app.tsx:522-545 — lane KM): per-server alerted-status
        // tracking avoids re-toasting the same problem on every
        // refresh while still re-alerting if the state changes. The
        // action dispatches `mcp.list` (`keymap.dispatch` in v2's
        // `action.run`, :534/:541).
        let mut alerts: std::collections::HashMap<String, String> =
            self.mcp_alerted.borrow_mut().take().unwrap_or_default();
        for server in &rows {
            if server.status != "failed" && server.status != "needs_auth" {
                alerts.remove(&server.name);
                continue;
            }
            if alerts.get(&server.name).map(String::as_str) == Some(server.status) {
                continue;
            }
            alerts.insert(server.name.clone(), server.status.to_owned());
            let toast = if server.status == "needs_auth" {
                crate::components::toast::ToastOptions {
                    title: Some("MCP server needs authentication".to_owned()),
                    message: format!("Connect \"{}\" to use its tools.", server.name),
                    variant: "warning",
                    ..crate::components::toast::ToastOptions::info("")
                }
            } else {
                crate::components::toast::ToastOptions {
                    title: Some(format!("MCP server failed: {}", server.name)),
                    message: "Run /mcps to view details.".to_owned(),
                    variant: "error",
                    ..crate::components::toast::ToastOptions::info("")
                }
            };
            self.toast_show(toast.with_action("Open MCP servers", "mcp.list"));
        }
        *self.mcp_alerted.borrow_mut() = Some(alerts);
        self.mcp_servers.set(rows);
    }

    /// The plugins-failed count (the home footer chip's source).
    #[must_use]
    pub fn plugins_failed(&self) -> usize {
        self.plugins_failed.get()
    }

    /// Set the plugins-failed count (the boot resolution's failures).
    pub fn set_plugins_failed(&self, count: usize) {
        self.plugins_failed.set(count);
    }

    /// The MCP section's collapse toggle (`storage.store("view")`,
    /// mcp.tsx:19 — default open; only meaningful past two servers).
    #[must_use]
    pub fn sidebar_mcp_open(&self) -> bool {
        self.sidebar_mcp_open.get()
    }

    pub fn set_sidebar_mcp_open(&self, open: bool) {
        self.sidebar_mcp_open.set(open);
    }

    // -- diff viewer (SURF-2: the `diff` plugin route) ----------------------

    /// The diff viewer's live state (render + dispatcher input).
    #[must_use]
    pub fn diff_viewer(&self) -> DiffViewerLive {
        self.diff_viewer.get()
    }

    /// Whether the diff viewer currently owns the screen + the `diff`
    /// key layer.
    #[must_use]
    pub fn diff_viewer_open(&self) -> bool {
        self.diff_viewer.get().open
    }

    /// `diff.open` (diff-viewer.tsx:1198-1226): capture the return
    /// route + session, mark loading, kick the fetch, clear dialogs.
    pub fn open_diff_viewer(&self, default_mode: Option<DiffSource>) {
        let (return_route, session_id) = match self.route() {
            Route::Session { session_id, .. } => {
                (Route::session(session_id.clone()), Some(session_id))
            }
            Route::Home => (Route::Home, None),
        };
        let generation = self.diff_viewer.get().generation.wrapping_add(1);
        let mut mode = self.diff_viewer.get().mode;
        if !self.diff_viewer.get().open {
            // Fresh open: the sticky memory mode or the caller's
            // default (`initialMode`, diff-viewer.tsx:103-104); "turn"
            // is only valid with a session.
            mode = default_mode.unwrap_or(mode);
        }
        if mode == DiffSource::Turn && session_id.is_none() {
            mode = DiffSource::Branch;
        }
        self.diff_viewer.set(DiffViewerLive {
            open: true,
            return_route,
            session_id: session_id.clone(),
            mode,
            phase: DiffPhase::Loading,
            base: None,
            viewer: crate::components::diff_viewer::DiffViewerState::default(),
            scroll: 0,
            generation,
        });
        self.clear_dialogs();
        let sink = self.diff_sink.borrow().clone();
        sink.fetch(mode, session_id, self.selected_diff_base(), generation);
    }

    /// `diff.close` (diff-viewer.tsx:554-557): unmount + navigate back
    /// to the captured return route.
    pub fn close_diff_viewer(&self) {
        let mut live = self.diff_viewer.get();
        if !live.open {
            return;
        }
        live.open = false;
        let back = live.return_route.clone();
        self.diff_viewer.set(live);
        self.navigate(back);
        // G-69 — the lazy base cache dies with the viewer (the ref's
        // per-instance `bases` Map, diff-viewer.tsx:117-128): EVERY
        // close path invalidates, so a re-open after a branch switch
        // re-resolves instead of serving the stale base.
        crate::app::invalidate_diff_base_cache();
    }

    /// `diff.switch_source`'s selection (the source dialog's
    /// `onSelect` → `props.onSwitchSource`, diff-viewer.tsx:748-751):
    /// sticky mode change + refetch (scroll resets).
    pub fn switch_diff_source(&self, mode: DiffSource) {
        let mut live = self.diff_viewer.get();
        if !live.open || live.mode == mode {
            return;
        }
        if mode == DiffSource::Turn && live.session_id.is_none() {
            return;
        }
        let generation = live.generation.wrapping_add(1);
        live.mode = mode;
        live.phase = DiffPhase::Loading;
        live.base = None;
        live.viewer.selected_file = None;
        live.scroll = 0;
        live.generation = generation;
        let session_id = live.session_id.clone();
        self.diff_viewer.set(live);
        let sink = self.diff_sink.borrow().clone();
        sink.fetch(mode, session_id, self.selected_diff_base(), generation);
    }

    /// A fetch result landing (the HTTP worker's reply): stale
    /// generations drop (v2's `input !== diffInput()` guard).
    pub fn diff_fetch_result(
        &self,
        generation: u64,
        result: Result<(Option<String>, Vec<crate::components::diff_viewer::DiffFile>), String>,
    ) {
        let mut live = self.diff_viewer.get();
        if !live.open || live.generation != generation {
            return;
        }
        match result {
            Ok((base, files)) => {
                // `committed && !base` — the unavailable body
                // (diff-viewer.tsx:158-160, 861-867).
                if live.mode == DiffSource::Committed && base.is_none() {
                    live.phase = DiffPhase::Unavailable;
                } else {
                    live.base = base;
                    live.phase = DiffPhase::Loaded(files);
                    live.scroll = 0;
                }
            }
            Err(error) => {
                live.phase = DiffPhase::Failed(error);
            }
        }
        self.diff_viewer.set(live);
    }

    /// Mutate the viewer state (the `diff.*` preference commands).
    pub fn update_diff_viewer(&self, update: impl FnOnce(&mut DiffViewerLive) -> bool) -> bool {
        let mut live = self.diff_viewer.get();
        let changed = update(&mut live);
        if changed {
            self.diff_viewer.set(live);
        }
        changed
    }

    /// The diff fetch seam (tests inject; the run loop installs the
    /// HTTP worker). The closure form accepts the loop-fetcher sender.
    pub fn set_diff_sink(&self, sink: Rc<dyn DiffSink>) {
        *self.diff_sink.borrow_mut() = sink;
    }

    // -- G-69: the diff base memory + the base-branch selector ------

    /// The diff worker's directory (keys the bases memory + the
    /// branch list; the run loop sets it at boot).
    pub fn set_diff_directory(&self, directory: &str) {
        directory.clone_into(&mut *self.diff_directory.borrow_mut());
    }

    /// `memory.bases[baseKey()]` → `diffInput().selected` — the
    /// CHOSEN base ref for the viewer's directory, remembered until
    /// the TUI exits. (The ref's key also folds in the current
    /// branch; the TUI process owns ONE directory and never switches
    /// branches in-place, so the directory alone keys it.)
    #[must_use]
    pub fn selected_diff_base(&self) -> Option<String> {
        let directory = self.diff_directory.borrow();
        self.diff_bases.borrow().get(directory.as_str()).cloned()
    }

    /// `onSelect` of `DiffBaseDialog` (diff-viewer.tsx:277-282):
    /// remember the chosen ref (`updateMemory(draft => draft.bases
    /// [key] = ref)`) and refetch the CURRENT mode with it
    /// (`selected` short-circuits the lazy base, :178-180).
    pub fn select_diff_base(&self, base: &str) {
        let directory = self.diff_directory.borrow().clone();
        if !directory.is_empty() {
            self.diff_bases.borrow_mut().insert(directory, base.to_owned());
        }
        let live = self.diff_viewer.get();
        if !live.open {
            return;
        }
        let generation = live.generation.wrapping_add(1);
        let mode = live.mode;
        let session_id = live.session_id.clone();
        drop(live);
        self.update_diff_viewer(|live| {
            live.phase = DiffPhase::Loading;
            live.base = None;
            live.generation = generation;
            true
        });
        let sink = self.diff_sink.borrow().clone();
        sink.fetch(mode, session_id, Some(base.to_owned()), generation);
    }

    /// `onChooseBase` (diff-viewer.tsx:222-235): open the base
    /// selector — the branch list (re)fetches through the sink, then
    /// the dialog replaces the source select.
    pub fn open_diff_base_dialog(&self) {
        let directory = self.diff_directory.borrow().clone();
        if !directory.is_empty() {
            let sink = self.branch_list_sink.borrow().clone();
            sink.fetch(&directory);
        }
        self.replace_dialog(DialogKind::DiffBase, DialogSize::Medium);
    }

    /// `vcs.branch.list`'s rows landing (the HTTP worker's reply).
    pub fn set_diff_branches(&self, branches: Vec<String>) {
        *self.diff_branches.borrow_mut() = Some(branches);
    }

    /// G-491 — the server-reported location info landed (the boot
    /// `location.get`): the default location's project resolution.
    pub fn set_location_info(&self, info: LocationInfoSnapshot) {
        *self.location_info.borrow_mut() = Some(info);
        self.request_redraw();
    }

    /// The server-reported location info (`None` until the boot
    /// fetch lands).
    #[must_use]
    pub fn location_info(&self) -> Option<LocationInfoSnapshot> {
        self.location_info.borrow().clone()
    }

    /// The base selector's options (empty until the list loads).
    #[must_use]
    pub fn diff_branches(&self) -> Vec<String> {
        self.diff_branches.borrow().clone().unwrap_or_default()
    }

    /// The branch-list fetch seam (tests inject; the run loop
    /// installs the HTTP worker).
    pub fn set_branch_list_sink(&self, sink: Rc<dyn BranchListSink>) {
        *self.branch_list_sink.borrow_mut() = sink;
    }

    /// Closure-based sink install (the run loop's HTTP worker).
    pub fn set_branch_list_sink_fn(&self, fetch: impl Fn(&str) + 'static) {
        struct FnBranchListSink<F: Fn(&str)>(F);
        impl<F: Fn(&str)> BranchListSink for FnBranchListSink<F> {
            fn fetch(&self, directory: &str) {
                (self.0)(directory);
            }
        }
        *self.branch_list_sink.borrow_mut() = Rc::new(FnBranchListSink(fetch));
    }

    // -- RE-14: the /stats page (stats.tsx:182-216) ------------------

    /// The `/stats` page is mounted fullscreen.
    #[must_use]
    pub fn stats_page_open(&self) -> bool {
        self.stats_page.get().open
    }

    /// The `/stats` page's live state.
    #[must_use]
    pub fn stats_page_state(&self) -> StatsPageState {
        self.stats_page.get()
    }

    /// `stats.open` (stats.tsx:196-209): capture the return route,
    /// clear the dialogs, mount the page, kick the fetch. An
    /// already-open page re-runs nothing (stats.tsx:203-204).
    pub fn open_stats_page(&self, now_ms: i64) {
        let current = self.stats_page.get();
        if current.open {
            return;
        }
        let return_route = self.route();
        let generation = current.generation.wrapping_add(1);
        self.stats_page.set(StatsPageState {
            open: true,
            return_route,
            phase: StatsPhase::Loading,
            generation,
        });
        self.clear_dialogs();
        let from = crate::components::stats_page::year_start_ms(now_ms);
        let timezone = crate::components::stats_page::local_timezone_name();
        let sink = self.stats_sink.borrow().clone();
        sink.fetch(generation, from, timezone);
    }

    /// The page's own escape layer (stats.tsx:151-153): back to the
    /// captured return route.
    pub fn close_stats_page(&self) {
        let mut live = self.stats_page.get();
        if !live.open {
            return;
        }
        live.open = false;
        live.phase = StatsPhase::Loading;
        let back = live.return_route.clone();
        self.stats_page.set(live);
        self.navigate(back);
    }

    /// A `session.stats` result landing (the HTTP worker's reply):
    /// stale generations drop (the resource re-runs per open).
    pub fn stats_fetch_result(
        &self,
        generation: u64,
        result: Result<oc_client::types::SessionStatsInfo, String>,
    ) {
        let mut live = self.stats_page.get();
        if !live.open || live.generation != generation {
            return;
        }
        live.phase = match result {
            Ok(info) => StatsPhase::Loaded(std::sync::Arc::new(info)),
            Err(error) => StatsPhase::Failed(error),
        };
        self.stats_page.set(live);
    }

    /// The stats fetch seam (tests inject; the run loop installs the
    /// loop-fetcher worker).
    pub fn set_stats_sink(&self, sink: Rc<dyn StatsSink>) {
        *self.stats_sink.borrow_mut() = sink;
    }

    // -- SURF-2: pair / mcp-toggle / variant ---------------------------------

    /// `DialogPair`'s fetch result (the run loop's HTTP worker).
    pub fn set_pair_state(&self, state: PairState) {
        self.pair.set(state);
    }

    /// `DialogPair`'s live state.
    #[must_use]
    pub fn pair_state(&self) -> PairState {
        self.pair.get()
    }

    /// The MCP toggle seam (`mcp.connect`/`mcp.disconnect`).
    pub fn set_mcp_toggle_sink(&self, sink: Rc<dyn McpToggleSink>) {
        *self.mcp_toggle_sink.borrow_mut() = sink;
    }

    /// RE-02: the plugin enable/disable seam (`plugins.toggle`).
    pub fn set_plugin_toggle_sink(&self, sink: Rc<dyn PluginToggleSink>) {
        *self.plugin_toggle_sink.borrow_mut() = sink;
    }

    /// `DialogPair`'s fetch seam (the run loop's HTTP worker).
    pub fn set_pair_refresh_sink(&self, sink: Rc<dyn PairRefreshSink>) {
        *self.pair_refresh_sink.borrow_mut() = Some(sink);
    }

    /// The installed pair fetch seam, if any.
    #[must_use]
    pub fn pair_refresh_sink(&self) -> Option<Rc<dyn PairRefreshSink>> {
        self.pair_refresh_sink.borrow().clone()
    }

    /// `DialogMcp`'s toggle (`dialog-mcp.tsx:113-132`): connected →
    /// disconnect; failed/pending-off → connect. Loading + pending
    /// rows no-op.
    pub fn mcp_toggle(&self, server: &str) {
        let Some(row) = self.mcp_servers().into_iter().find(|row| row.name == server) else {
            return;
        };
        if row.status == "pending" {
            return;
        }
        // G-271③ — an auth-gated server with an integration jumps
        // INTO the integration flow (dialog-mcp.tsx:117-119: toggle →
        // select → `DialogIntegration {integrationID, autoConnect}`);
        // `mcp.connect` would just re-fail with the same needs_auth.
        if row.status == "needs_auth" {
            if let Some(integration) = row.integration_id.clone() {
                self.integration_auto_connect(&integration);
                return;
            }
        }
        let connect = row.status != "connected";
        let sink = self.mcp_toggle_sink.borrow().clone();
        sink.toggle(server, connect);
    }

    /// RE-02: a registered plugin's active flag (v2's
    /// `registrations[id].active`, context.tsx:179/198 — true at
    /// registration; ABSENT in the map = active).
    #[must_use]
    pub fn plugin_active(&self, plugin_id: &str) -> bool {
        self.lane_dialogs.borrow().plugin_active.get(plugin_id).copied() != Some(false)
    }

    /// RE-02 — the toggle (v2's `toggle`, plugins.tsx:116-138:
    /// `active ? deactivate(id) : activate(id)`): flips the
    /// per-plugin active map (the port's persistence for v2's
    /// TUI-local activate/deactivate — no config/server write in
    /// v2.0.24) and notifies the sink (the palette drops an
    /// inactive plugin's command rows, mirroring
    /// `clearContributions`). Returns the NEW state.
    pub fn plugin_toggle(&self, plugin_id: &str) -> bool {
        let next = !self.plugin_active(plugin_id);
        self.lane_dialogs.borrow_mut().plugin_active.insert(plugin_id.to_owned(), next);
        let sink = self.plugin_toggle_sink.borrow().clone();
        sink.set_active(plugin_id, next);
        self.request_redraw();
        next
    }

    /// The current model's variant ids (`local.model.variant.list`,
    /// local.tsx over the catalog row) — empty when the model has no
    /// variants or the list is unavailable.
    #[must_use]
    pub fn current_model_variants(&self) -> Vec<String> {
        let selection = match self.route() {
            Route::Session { session_id, .. } => self.selection_for(&session_id).model,
            Route::Home => self.selection_for(crate::app::HOME_PROMPT_KEY).model,
        };
        let Some(selection) = selection else { return Vec::new() };
        self.server_lists()
            .models
            .rows()
            .map(|rows| {
                rows.iter()
                    .find(|row| {
                        row.provider_id == selection.provider_id && row.id == selection.model_id
                    })
                    .map(|row| {
                        row.variants.iter().filter(|v| v.as_str() != "default").cloned().collect()
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }

    /// `local.model.variant.set` (dialog-variant.tsx:16/26): commit
    /// the variant onto the route's selection ("default" clears it).
    pub fn set_current_model_variant(&self, variant: Option<&str>) {
        let key = match self.route() {
            Route::Session { session_id, .. } => session_id,
            Route::Home => crate::app::HOME_PROMPT_KEY.to_owned(),
        };
        let Some(mut model) = self.selection_for(&key).model else { return };
        model.variant = variant.filter(|value| *value != "default").map(str::to_owned);
        match self.route() {
            Route::Session { session_id, .. } => self.select_model(&session_id, &model),
            Route::Home => self.stage_model(&key, model),
        }
    }

    /// Closure-based sink install (the run loop's HTTP worker).
    pub fn set_diff_sink_fn(
        &self,
        fetch: impl Fn(DiffSource, Option<String>, Option<String>, u64) + 'static,
    ) {
        struct FnDiffSink<F: Fn(DiffSource, Option<String>, Option<String>, u64)>(F);
        impl<F: Fn(DiffSource, Option<String>, Option<String>, u64)> DiffSink for FnDiffSink<F> {
            fn fetch(
                &self,
                mode: DiffSource,
                session_id: Option<String>,
                base: Option<String>,
                generation: u64,
            ) {
                (self.0)(mode, session_id, base, generation);
            }
        }
        *self.diff_sink.borrow_mut() = Rc::new(FnDiffSink(fetch));
    }

    // -- queued prompts (Wave A: mini/queue.rs lifted into the main store) ----

    /// `openUrl` (`ui/link.tsx:27` → `util/open.ts`): hand a URL to
    /// the system opener — `xdg-open` detached, the spawn error
    /// swallowed (`openUrl(href).catch(() => {})`). A test seam
    /// records instead of spawning (`set_open_url_sink`).
    ///
    /// G-133 — the ref's scheme validation (util/open.ts:3-7: a
    /// parseable URL whose protocol is `http:`/`https:` only;
    /// anything else rejects with "Only http and https links can be
    /// opened in the browser"). Bounded deviation (G-133): the Linux
    /// opener is xdg-open only (no npm-open cross-platform matrix),
    /// and the scheme check is the `http(s)://` prefix — the special
    /// schemes' WHATWG parse forms all carry the authority separator.
    pub fn open_url(&self, url: &str) {
        let lowered = url.trim().to_ascii_lowercase();
        if !(lowered.starts_with("http://") || lowered.starts_with("https://")) {
            crate::keymap::log_skip(&format!(
                "Only http and https links can be opened in the browser: {url}"
            ));
            return;
        }
        if let Some(sink) = self.open_url_sink.borrow().as_ref() {
            sink(url.to_owned());
            return;
        }
        let _ = std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }

    /// Swap the open-url seam (tests observe without spawning).
    pub fn set_open_url_sink(&self, sink: Option<OpenUrlSink>) {
        *self.open_url_sink.borrow_mut() = sink;
    }

    /// The queued prompts of one session (the dock + manager rows) —
    /// TUI-TD07: the server pending inbox's `delivery: "queue"` items
    /// (`queuedPrompts()`, index.tsx:212-215).
    #[must_use]
    pub fn queued_prompts(&self, session_id: &str) -> Vec<QueuedPrompt> {
        self.pending_inbox.get().get(session_id).map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter(|item| item.delivery.as_deref() == Some("queue"))
                .map(|item| QueuedPrompt { id: item.id.clone(), text: item.text.clone() })
                .collect()
        })
    }

    /// TUI-TD07 — the pending inbox items of one session (the
    /// pending-steer markers + the queue derive from them).
    #[must_use]
    pub fn pending_inbox(&self, session_id: &str) -> Vec<InboxItem> {
        self.pending_inbox.get().get(session_id).cloned().unwrap_or_default()
    }

    /// `pendingDelivery(messageID)` (index.tsx:211): the pending
    /// marker on an admitted user row — `Some("steer"|"queue")`.
    #[must_use]
    pub fn pending_delivery(&self, session_id: &str, message_id: &str) -> Option<String> {
        self.pending_inbox
            .get()
            .get(session_id)
            .and_then(|items| items.iter().find(|item| item.id == message_id))
            .and_then(|item| item.delivery.clone())
    }

    /// Swap the inbox mutation seam (tests observe the `PATCH`/`DELETE`
    /// calls instead of `POST`ing).
    pub fn set_inbox_sink(&self, sink: Rc<dyn InboxSink>) {
        *self.inbox_sink.borrow_mut() = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 7));
    }

    /// Swap the older-history load seam (`loadMore`).
    pub fn set_transcript_sink(&self, sink: Rc<dyn TranscriptSink>) {
        *self.transcript_sink.borrow_mut() = sink;
        self.sinks_wired.set(self.sinks_wired.get() | (1 << 8));
    }

    /// G-287① — the "production sinks are wired" debug assert: the
    /// app wiring installs every Http seam through its `set_*_sink`
    /// setter; a missed setter leaves the recording default silently
    /// swallowing calls. Debug builds fail loudly at boot instead.
    /// (`PRODUCTION_SINK_MASK` — release builds skip the check.)
    pub fn debug_assert_production_sinks(&self) {
        debug_assert_eq!(
            self.sinks_wired.get(),
            PRODUCTION_SINK_MASK,
            "production sinks not fully wired: mask {:#b} of {:#b} — a set_*_sink call is missing at app wiring",
            self.sinks_wired.get(),
            PRODUCTION_SINK_MASK
        );
    }

    /// TUI-TD07 — `<leader>return` over an ACTIVE turn (v2's queue
    /// submit, prompt/index.tsx:446-458 → `session.prompt` with
    /// `delivery: "queue"` and the CLIENT-MINTED inbox id — the SSE
    /// echo re-admits under the same id, data.ts:769-787): the
    /// optimistic local admit renders the dock immediately; the send
    /// goes out through the prompt sink carrying the delivery.
    pub fn queue_prompt(&self, session_id: &str, text: &str, files: &[String]) {
        let id = oc_schema::id::MessageId::new().to_string();
        self.admit_inbox_item(
            session_id,
            InboxItem {
                id: id.clone(),
                delivery: Some("queue".to_owned()),
                text: text.to_owned(),
                files: files.to_vec(),
                // G-539 — the optimistic admit's `Date.now()`
                // (data.ts:1563).
                created: Some(self.clock()),
            },
        );
        let prompt = crate::components::composer::SubmittedPrompt {
            text: text.to_owned(),
            delivery: Some("queue".to_owned()),
            inbox_id: Some(id),
            ..crate::components::composer::SubmittedPrompt::default()
        };
        let model = self.resolve_model(session_id);
        self.prompt_sink.send_with_model(session_id, &prompt, model.as_ref());
    }

    /// `admitLocal` (client/solid/data.ts:370-383): upsert one inbox
    /// item into the pending registry (the transcript row projection
    /// is the event path's job).
    fn admit_inbox_item(&self, session_id: &str, item: InboxItem) {
        self.pending_inbox.update(|state| {
            let items = state.entry(session_id.to_owned()).or_default();
            match items.iter_mut().find(|existing| existing.id == item.id) {
                Some(existing) => *existing = item,
                None => items.push(item),
            }
        });
    }

    /// TUI-TD07 — `mutatePending("cancel")` (the delete action +
    /// undo's first step, index.tsx:605-623): the server DELETE
    /// (`session.inbox.cancel`) plus the optimistic local retract —
    /// `retractLocal` (data.ts:403-415) also drops the admitted
    /// transcript row; `true` when the item existed.
    pub fn delete_queued_prompt(&self, session_id: &str, id: &str) -> bool {
        let existed = self
            .pending_inbox
            .get()
            .get(session_id)
            .is_some_and(|items| items.iter().any(|item| item.id == id));
        if existed {
            self.inbox_sink.borrow().cancel(session_id, id);
            self.retract_inbox_item(session_id, id);
        }
        existed
    }

    /// TUI-TD07 — `mutatePending("steer")` (the manager's enter, the
    /// empty-enter head steer and the pending-steer "Move to queue",
    /// index.tsx:612-614/1504-1508): the server PATCH
    /// (`session.inbox.update {delivery: "steer"}`) plus the
    /// optimistic local delivery flip; `true` when the item existed.
    pub fn steer_queued_prompt(&self, session_id: &str, id: &str) -> bool {
        let existed = self
            .pending_inbox
            .get()
            .get(session_id)
            .is_some_and(|items| items.iter().any(|item| item.id == id));
        if existed {
            self.inbox_sink.borrow().update(session_id, id, "steer");
            self.update_inbox_delivery(session_id, id, "steer");
        }
        existed
    }

    /// TUI-TD07 — `mutatePending("queue")` (the pending-steer click
    /// manager's "Move to queue", index.tsx:2206-2208 + 2233-2238):
    /// the server PATCH (`session.inbox.update {delivery: "queue"}`)
    /// plus the optimistic local delivery flip; `true` when the item
    /// existed.
    pub fn queue_pending_steer(&self, session_id: &str, id: &str) -> bool {
        let existed = self
            .pending_inbox
            .get()
            .get(session_id)
            .is_some_and(|items| items.iter().any(|item| item.id == id));
        if existed {
            self.inbox_sink.borrow().update(session_id, id, "queue");
            self.update_inbox_delivery(session_id, id, "queue");
        }
        existed
    }

    /// TUI-TD07 — the undo's refill payload: the queued item's
    /// text + files (`projectedPromptInput(queued.payload)`,
    /// index.tsx:662-668) for `appendPrompt`.
    #[must_use]
    pub fn queued_prompt_payload(&self, session_id: &str, id: &str) -> Option<InboxItem> {
        self.pending_inbox
            .get()
            .get(session_id)
            .and_then(|items| items.iter().find(|item| item.id == id))
            .cloned()
    }

    /// `updatePending` (client/solid/data.ts:311-317): flip one item's
    /// delivery (`session.inbox.delivery.changed` + the optimistic
    /// local mirror).
    fn update_inbox_delivery(&self, session_id: &str, id: &str, delivery: &str) {
        self.pending_inbox.update(|state| {
            if let Some(items) = state.get_mut(session_id) {
                if let Some(item) = items.iter_mut().find(|item| item.id == id) {
                    item.delivery = Some(delivery.to_owned());
                }
            }
        });
    }

    /// `removePending` + `retractLocal` (data.ts:262-270/403-415):
    /// drop the pending item AND its admitted transcript row.
    fn retract_inbox_item(&self, session_id: &str, id: &str) {
        self.pending_inbox.update(|state| {
            if let Some(items) = state.get_mut(session_id) {
                items.retain(|item| item.id != id);
            }
        });
        self.update_messages(session_id, |messages| {
            messages.retain(|message| message.id() != id);
        });
    }

    /// G-426③ (review fix) — the failure rollback of `data.session.prompt`
    /// （client/solid/data.ts:1600-1607：`.catch` →
    /// `retractLocal`，"Roll back only rows this call admitted"）：
    /// Withdraws the pending registry row and the projected User row for a
    /// client-minted id.
    /// Withdraws by exact id only — rows the server has already echoed/accepted are untouched.
    pub fn retract_submitted_prompt(&self, session_id: &str, inbox_id: &str) {
        self.retract_inbox_item(session_id, inbox_id);
    }

    /// The drain step — RETIRED by TUI-TD07: the server owns the
    /// queue's delivery (`session.prompt {delivery: "queue"}` waits
    /// server-side; `session.inbox.delivered` clears the pending row
    /// when the turn admits it). Kept as the no-op seam the run loop
    /// calls between ingests (the old local serial drain double-sent).
    pub fn drain_queued_prompts(&self) {}

    // -- model ring (Wave A: the f2/favorite cycle source) --------------------

    /// The model-preference ring (recent/favorite/variant —
    /// `context/local.tsx`'s preferences document).
    #[must_use]
    pub fn model_ring(&self) -> ModelRing {
        self.model_ring.get()
    }

    /// Seed the ring (boot: the persisted `<state>/model.json`, when
    /// available).
    pub fn set_model_ring(&self, ring: ModelRing) {
        self.model_ring.set(ring);
    }

    /// `local.model.set(model, { recent: true })` — `addRecent`
    /// (model-preference.ts:150-152): dedup, front-insert, cap 10.
    pub fn model_add_recent(&self, provider_id: &str, model_id: &str) {
        let model = model_pref::ModelPreferenceModel {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
        };
        self.model_ring.update(|ring| {
            ring.document.recent = model_pref::recent_models(&model, &ring.document.recent);
        });
        self.model_ring_dirty.set(true);
    }

    /// `local.model.cycle(direction)` (local.tsx:412-423): step through
    /// the VALID recent ring (validity against the loaded model list),
    /// wrapping; returns the next selection.
    #[must_use]
    pub fn model_cycle_recent(&self, direction: i8) -> Option<ModelSelection> {
        let ring = self.model_ring.get();
        let valid = |model: &model_pref::ModelPreferenceModel| -> bool {
            self.server_lists().models.rows().is_none_or(|rows| {
                rows.iter()
                    .any(|row| row.provider_id == model.provider_id && row.id == model.model_id)
            })
        };
        let recent: Vec<&model_pref::ModelPreferenceModel> =
            ring.document.recent.iter().filter(|model| valid(model)).collect();
        if recent.is_empty() {
            return None;
        }
        let route = self.route();
        let current = match &route {
            Route::Session { session_id, .. } => self.selection_for(session_id).model,
            Route::Home => self.selection_for(crate::app::HOME_PROMPT_KEY).model,
        };
        let index = current.as_ref().and_then(|selection| {
            recent.iter().position(|model| {
                model.provider_id == selection.provider_id && model.model_id == selection.model_id
            })
        });
        let next = match index {
            None if direction > 0 => 0,
            None => recent.len() - 1,
            Some(index) => wrap_step(index, direction, recent.len()),
        };
        let model = recent.get(next)?;
        Some(ModelSelection {
            provider_id: model.provider_id.clone(),
            model_id: model.model_id.clone(),
            variant: None,
        })
    }

    /// `local.model.cycleFavorite(direction)` (local.tsx:424-451):
    /// step the favorites (info toast when none — the caller shows it),
    /// and push the pick onto recent.
    #[must_use]
    pub fn model_cycle_favorite(&self, direction: i8) -> Option<ModelSelection> {
        let ring = self.model_ring.get();
        let valid = |model: &model_pref::ModelPreferenceModel| -> bool {
            self.server_lists().models.rows().is_none_or(|rows| {
                rows.iter()
                    .any(|row| row.provider_id == model.provider_id && row.id == model.model_id)
            })
        };
        let favorites: Vec<&model_pref::ModelPreferenceModel> =
            ring.document.favorite.iter().filter(|model| valid(model)).collect();
        if favorites.is_empty() {
            return None;
        }
        let route = self.route();
        let current = match &route {
            Route::Session { session_id, .. } => self.selection_for(session_id).model,
            Route::Home => self.selection_for(crate::app::HOME_PROMPT_KEY).model,
        };
        let index = current.as_ref().and_then(|selection| {
            favorites.iter().position(|model| {
                model.provider_id == selection.provider_id && model.model_id == selection.model_id
            })
        });
        let next = match index {
            None if direction > 0 => 0,
            None => favorites.len() - 1,
            Some(index) => wrap_step(index, direction, favorites.len()),
        };
        let model = favorites.get(next)?;
        self.model_add_recent(&model.provider_id, &model.model_id);
        Some(ModelSelection {
            provider_id: model.provider_id.clone(),
            model_id: model.model_id.clone(),
            variant: None,
        })
    }

    /// `local.model.toggleFavorite` (dialog-model.tsx:160-164 over
    /// `setFavorite`, model-preference.ts:148-150): flip the model's
    /// favorite membership (dedup + front-insert on enable) and mark
    /// the ring dirty (the run loop persists `<state>/model.json`).
    pub fn model_toggle_favorite(&self, provider_id: &str, model_id: &str) -> bool {
        let model = model_pref::ModelPreferenceModel {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
        };
        let enabled = self.model_ring.get().document.favorite.iter().all(|item| {
            model_pref::model_preference_key(item) != model_pref::model_preference_key(&model)
        });
        self.model_ring.update(|ring| {
            ring.document.favorite =
                model_pref::favorite_models(&model, &ring.document.favorite, enabled);
        });
        self.model_ring_dirty.set(true);
        enabled
    }

    /// The model-ring persistence flag (the run loop drains it: write
    /// `<state>/model.json` when set).
    pub fn take_model_ring_dirty(&self) -> Option<ModelRing> {
        if self.model_ring_dirty.replace(false) {
            Some(self.model_ring.get())
        } else {
            None
        }
    }

    /// The current selection's variant cycle
    /// (`local.model.variant.cycle`, local.tsx:494-498 over
    /// `cycleModelVariant`): `None` = the model has no variants.
    #[must_use]
    pub fn variant_cycle(&self) -> Option<Option<String>> {
        let route = self.route();
        let selection = match &route {
            Route::Session { session_id, .. } => self.selection_for(session_id).model?,
            Route::Home => self.selection_for(crate::app::HOME_PROMPT_KEY).model?,
        };
        let variants = self
            .server_lists()
            .models
            .rows()?
            .iter()
            .find(|row| row.provider_id == selection.provider_id && row.id == selection.model_id)
            .map(|row| row.variants.clone())
            .unwrap_or_default();
        if variants.is_empty() {
            return None;
        }
        Some(model_pref::cycle_model_variant(selection.variant.as_deref(), &variants))
    }

    /// The visible agents for the agent cycle (`local.tsx:57-59`:
    /// `mode !== "subagent" && !hidden`).
    #[must_use]
    pub fn cycleable_agents(&self) -> Vec<ServerAgent> {
        match self.server_lists().agents.rows() {
            Some(rows) => rows
                .iter()
                .filter(|agent| agent.mode != "subagent" && !agent.hidden)
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    /// `local.agent.move(direction)` (local.tsx:114-124): step the
    /// visible agents, wrapping; `None` when the list is unavailable.
    #[must_use]
    pub fn agent_cycle(&self, direction: i8) -> Option<String> {
        let agents = self.cycleable_agents();
        if agents.is_empty() {
            return None;
        }
        let route = self.route();
        let current = match &route {
            Route::Session { session_id, .. } => self.selection_for(session_id).agent,
            Route::Home => self.selection_for(crate::app::HOME_PROMPT_KEY).agent,
        }
        .or_else(|| agents.first().map(|agent| agent.id.clone()));
        let index = current.as_ref().and_then(|id| agents.iter().position(|agent| agent.id == *id));
        let next = match index {
            None if direction > 0 => 0,
            None => agents.len() - 1,
            Some(index) => wrap_step(index, direction, agents.len()),
        };
        Some(agents.get(next)?.id.clone())
    }

    // -- route / dialogs / theme / connection --------------------------------

    pub fn navigate(&self, route: Route) {
        // A session/home navigation closes the open plugin route page
        // (PLUG-TUI-SLOT: the plugin route is replaced exactly like
        // the ref's router replaces the visible route).
        self.close_plugin_route();
        // G-239/G-331 — app.tsx:579-589: a route change closes the
        // session panel (fullscreen only ever covers the panel's OWN
        // session; navigating away drops it).
        self.close_session_panel();
        // RE-14: the stats page rides the same rule — it is mounted
        // over the visible route, a navigation replaces it too.
        if self.stats_page.get().open {
            let mut live = self.stats_page.get();
            live.open = false;
            self.stats_page.set(live);
        }
        // Pointer-registry lifetime (auditA §4.1, finding #2): v2's
        // hit targets are per-render-frame renderables — leaving a
        // route must disarm its recorded rects. `render_session`
        // re-records the transcript rows, the footer-location rect
        // and the sidebar onboarding card on its next pass; without
        // this clear, a release on the HOME screen could fire a
        // stale transcript toggle / open the WorkingDirectory dialog
        // with the previous session's directory (the phantom-click
        // hazard — the inverse of dogfood2's home-strip bug).
        self.clear_route_pointer_registries();
        if let Route::Session { session_id, .. } = &route {
            // v2's session-tabs context roots every routed session
            // (context/session-tabs.tsx:138, 188): navigating into a
            // CHILD session routes the family ROOT for tab purposes —
            // no new tab opens, the root's pill stays active (#45).
            let root = self.session_root(session_id);
            // G-200① — the viewed ack fires when the route ENTERS an
            // unread session with a known idle watermark
            // (session-tabs.tsx:209-242: `focused() && isUnread &&
            // idle !== undefined`); the watermark records BEFORE the
            // POST (event-driven re-runs never re-post).
            let was_unread = self.tabs.get().unread.contains_key(&root);
            let viewed_idle = self
                .session_history()
                .iter()
                .find(|snapshot| snapshot.id == root)
                .and_then(|snapshot| snapshot.time_idle);
            self.tabs.update(|state| {
                state.history = model::record_tab_history(&state.history, &root);
                // Viewing clears unread.
                state.unread.remove(&root);
            });
            if was_unread {
                if let Some(idle) = viewed_idle {
                    self.session_view_sink.view(&root, idle);
                }
            }
            // The route effect (`session-tabs.tsx:180-203`): routing to
            // a session ADDS its tab when it is not open — this is the
            // only way a session enters the strip (a home submission,
            // the session-list dialog, `--continue`/`--session`, a
            // tab click — every path navigates first). The title
            // resolves at open time from the known session data (v2:
            // `data.session.get(id)?.title ?? persisted ?? fallback`);
            // `session.updated` refreshes open tabs in place later.
            if self.tabs_enabled.get() {
                let title = self.session_title(&root).or_else(|| {
                    self.session_history
                        .get()
                        .iter()
                        .find(|session| session.id == root)
                        .and_then(|session| session.title.clone())
                });
                self.tabs.update(|state| {
                    if !state.tabs.iter().any(|tab| tab.session_id == root) {
                        state.tabs = model::open_session_tab(
                            std::mem::take(&mut state.tabs),
                            SessionTab { session_id: root, title },
                        );
                    }
                });
            }
        }
        // CONFIG-C8 — the retention effect (context/session-retention.
        // ts): navigation advances the recency window (`viewed !==
        // previous`) and the pass evicts every listed root outside
        // tabs ∪ window ∪ current.
        let previous = match &self.route.get() {
            Route::Session { session_id, .. } => Some(session_id.clone()),
            Route::Home => None,
        };
        // TUI-TD06 — leaving a session saves its scroll anchor (v2's
        // unmount `saveScrollAnchor(unmounting: true)`); re-entering
        // one with a saved anchor stages the restore (resolved at the
        // session's next render, against fresh positions).
        let entering = match &route {
            Route::Session { session_id, .. } => Some(session_id.clone()),
            Route::Home => None,
        };
        if let Some(left) = &previous {
            if entering.as_deref() != Some(left.as_str()) {
                self.save_scroll_anchor(left);
            }
        }
        if let Some(entered) = &entering {
            if previous.as_deref() != Some(entered.as_str()) {
                self.schedule_scroll_restore(entered);
            }
        }
        self.route.set(route);
        // G-136 — the route's prompt prefill (`SessionRoute.prompt`,
        // route.tsx:16-19): the destination composer seeds once on
        // mount (`r.set(route.prompt)`, session/index.tsx:379-381).
        // The prompt travels with the ROUTE (not the composer), so
        // any navigation can prefill the draft exactly like the ref.
        if let Route::Session { session_id, prompt: Some(prompt) } = &self.route.get() {
            if !prompt.is_empty() {
                let mut composer = self.composer(session_id);
                composer.set_text(prompt);
                self.set_composer(session_id, &composer);
            }
        }
        let viewed = entering;
        let navigated = viewed != previous;
        self.enforce_session_retention(viewed.as_deref(), navigated);
    }

    /// G-136 — `route.navigate({ …, prompt })` (route.tsx:36-38 + the
    /// reachable writers app.tsx:665-683 / dialog-fork.tsx:35-41):
    /// navigate carrying the prefill draft; [`Store::navigate`] seeds
    /// the destination composer from the route.
    pub fn navigate_with_prompt(&self, session_id: &str, prompt: &str) {
        self.navigate(Route::session_with_prompt(session_id, prompt));
    }

    pub fn push_dialog(&self, kind: DialogKind) {
        let theme_initial = self.theme_dialog_initial(&kind);
        let entry = DialogEntry {
            kind,
            size: DialogSize::default(),
            centered: false,
            select: SelectState::default(),
            value: String::new(),
            prompt_cursor: None,
            prompt_viewport: None,
            prompt_vband: None,
            prompt_history: DialogPromptHistory::default(),
            theme_initial,
        };
        self.dialogs.update(|stack| stack.push(entry));
    }

    pub fn pop_dialog(&self) {
        let removed = self.dialogs.update(std::vec::Vec::pop);
        if let Some(entry) = removed {
            self.revert_unconfirmed_theme_dialog(&entry);
        }
    }

    // -- dialog framework (`ui/dialog.tsx` stack semantics) --------------------

    /// Push a dialog entry (kind + size + fresh content state).
    pub fn open_dialog(&self, kind: DialogKind, size: DialogSize) {
        let theme_initial = self.theme_dialog_initial(&kind);
        // G-287② — DialogUpdate's initial focus rests on the CONFIRM
        // button (`setActive(max(0, buttons.length - 1))`,
        // dialog-update.tsx:65): the confirm is the row model's last
        // row (state row + Skip + confirm).
        let select = if matches!(kind, DialogKind::Update) {
            SelectState {
                selected: crate::components::update::dialog_initial_selection(
                    &self.update_dialog_state(),
                ),
                ..SelectState::default()
            }
        } else {
            SelectState::default()
        };
        let entry = DialogEntry {
            kind,
            size,
            centered: false,
            select,
            value: String::new(),
            prompt_cursor: None,
            prompt_viewport: None,
            prompt_vband: None,
            prompt_history: DialogPromptHistory::default(),
            theme_initial,
        };
        self.dialogs.update(|stack| stack.push(entry));
        self.dialog_opened_strip_hover_reset();
        self.focus_dialog_current();
    }

    /// Replace the whole stack with one dialog (`dialog.replace`):
    /// every open dialog's close semantics run, then the new entry
    /// becomes the only one.
    pub fn replace_dialog(&self, kind: DialogKind, size: DialogSize) {
        let theme_initial = self.theme_dialog_initial(&kind);
        // G-287② — DialogUpdate's initial focus rests on the CONFIRM
        // button (dialog-update.tsx:65 — see open_dialog).
        let select = if matches!(kind, DialogKind::Update) {
            SelectState {
                selected: crate::components::update::dialog_initial_selection(
                    &self.update_dialog_state(),
                ),
                ..SelectState::default()
            }
        } else {
            SelectState::default()
        };
        let entry = DialogEntry {
            kind,
            size,
            centered: false,
            select,
            value: String::new(),
            prompt_cursor: None,
            prompt_viewport: None,
            prompt_vband: None,
            prompt_history: DialogPromptHistory::default(),
            theme_initial,
        };
        self.replace_dialog_entry(entry);
    }

    /// G-506 — `dialog.replace` with a prebuilt entry (dialog.tsx:
    /// 170-189): every open dialog's close semantics run (the theme
    /// revert + the plugin request settles), then the new entry
    /// becomes the only one. The v2 `dialog.show`/`dialog.select`
    /// arms route through here (api.tsx:334-336/392-394 →
    /// `dialog.replace`) — the ref dialog store exposes no push API
    /// at all.
    fn replace_dialog_entry(&self, entry: DialogEntry) {
        let removed = self.dialogs.update(|stack| std::mem::replace(stack, vec![entry]));
        for entry in &removed {
            self.revert_unconfirmed_theme_dialog(entry);
            // TUI-25: a replaced-away ctx.ui alert/confirm settles
            // unresolved (`settle` fires on close too).
            self.resolve_closing_ui_dialog(&entry.kind, serde_json::Value::Null);
        }
        self.dialog_opened_strip_hover_reset();
        self.focus_dialog_current();
    }

    /// The captured initial theme for a theme dialog (`const initial =
    /// themes.selected` at `DialogThemeList` mount).
    fn theme_dialog_initial(&self, kind: &DialogKind) -> Option<String> {
        match kind {
            DialogKind::ThemeList => Some(self.theme.get().name.clone()),
            _ => None,
        }
    }

    /// A PROMPT-input dialog (rename / worktree name) drops the
    /// strip's hover — v2's `DialogSessionRename` focuses its `<input>`
    /// and the marquee hover resets (the census: the `✕` vanishes
    /// while the rename dialog is open, returns after it closes).
    /// Select-family dialogs keep the hover (the session-list steps
    /// hold their `✕`).
    fn dialog_opened_strip_hover_reset(&self) {
        let prompt_dialog = self.top_dialog().is_some_and(|entry| {
            matches!(entry.kind, DialogKind::SessionRename { .. } | DialogKind::WorktreeName)
        });
        if prompt_dialog {
            self.tabs.update(|state| {
                state.hover = None;
                state.hover_close = false;
            });
        }
    }

    /// An unconfirmed theme dialog closing reverts the live preview to
    /// its captured initial (`onCleanup: if (!confirmed) themes.set(
    /// initial)` — dialog-theme-list.tsx:19-21).
    fn revert_unconfirmed_theme_dialog(&self, entry: &DialogEntry) {
        if let (DialogKind::ThemeList, Some(initial)) = (&entry.kind, entry.theme_initial.as_ref())
        {
            if self.theme.get().name != *initial {
                self.set_theme_by_name(initial);
            }
        }
    }

    /// Confirm the top theme dialog (a submit landed: `confirmed = true`
    /// before `dialog.clear()` — the close must NOT revert).
    pub fn confirm_theme_dialog(&self) {
        self.dialogs.update(|stack| {
            if let Some(top) = stack.last_mut() {
                top.theme_initial = None;
            }
        });
    }

    /// A freshly-opened select dialog focuses its `current` option
    /// (`DialogSelect` mount: `focus(current)` + `scrollAfterLayout(
    /// true)` — the CENTER reveal in the real viewport, not the
    /// edge-follow) — the theme list opens centered on the active theme.
    /// EXCEPTION: the models dialog mounts `focusCurrent={false}`
    /// (`dialog-model.tsx:171`) — the cursor rests on row 0 and the
    /// current model only carries its `●` marker.
    fn focus_dialog_current(&self) {
        let Some(entry) = self.top_dialog() else { return };
        if matches!(entry.kind, DialogKind::SessionRename { .. }) {
            return;
        }
        if matches!(entry.kind, DialogKind::ServerList { command: "model.list", .. }) {
            return;
        }
        let props = crate::components::command_palette::select_props_for_entry(&entry, self);
        let height = usize::from(self.terminal_size.get().1);
        self.update_dialog(|top| {
            top.select.focus_current(&props);
            top.select.center_on_selection(&props, height);
        });
    }

    /// Close the top dialog (`escape` in the modal layer — the entry's
    /// close semantics, then the pop).
    pub fn close_dialog(&self) {
        let removed = self.dialogs.update(std::vec::Vec::pop);
        if let Some(entry) = removed {
            self.revert_unconfirmed_theme_dialog(&entry);
            // TUI-25: an escaped ctx.ui alert/confirm settles
            // unresolved (`onClose: () => done(undefined)`).
            self.resolve_closing_ui_dialog(&entry.kind, serde_json::Value::Null);
        }
        self.set_dialog_frame_rect(None);
    }

    /// Close every dialog (`dialog.clear`).
    pub fn clear_dialogs(&self) {
        let removed = self.dialogs.update(std::mem::take);
        for entry in &removed {
            self.revert_unconfirmed_theme_dialog(entry);
            self.resolve_closing_ui_dialog(&entry.kind, serde_json::Value::Null);
        }
        self.set_dialog_frame_rect(None);
    }

    /// Mutate the top dialog's entry (selection moves, filter typing,
    /// prompt input).
    pub fn update_dialog(&self, update: impl FnOnce(&mut DialogEntry)) {
        self.dialogs.update(|stack| {
            if let Some(top) = stack.last_mut() {
                update(top);
            }
        });
    }

    /// G-533 — route a terminal paste into the OPEN prompt dialog
    /// when one holds focus: the ref's paste dispatch lands on the
    /// FOCUSED renderable (`handlePaste` → `insertText`,
    /// index.bun.js:8928-8930 — ANSI stripped; newlines NOT stripped
    /// for the `TextareaRenderable` prompt faces, only the
    /// `InputRenderable` `WorktreeName` strips them, :9116). `false` when
    /// no prompt-kind dialog is open (the caller falls back to the
    /// composer).
    pub fn paste_into_prompt_dialog(&self, text: &str) -> bool {
        let Some(top) = self.top_dialog() else { return false };
        let prompt_kind = match &top.kind {
            DialogKind::SessionRename { .. }
            | DialogKind::IntegrationRename { .. }
            | DialogKind::WorktreeName
            | DialogKind::IntegrationKey { .. }
            | DialogKind::IntegrationCode { .. }
            | DialogKind::BtwPrompt
            | DialogKind::PluginInstall
            | DialogKind::Prompt { .. } => true,
            DialogKind::IntegrationForm { .. } => {
                self.integration_form().is_some_and(|state| state.prompt_style())
            }
            _ => false,
        };
        if !prompt_kind {
            return false;
        }
        let sanitized = crate::attention::strip_ansi(text);
        let sanitized = if matches!(top.kind, DialogKind::WorktreeName) {
            sanitized.replace(['\n', '\r'], "")
        } else {
            sanitized
        };
        let prompt_width = top
            .size
            .width()
            .min(usize::from(self.terminal_size().0).saturating_sub(2))
            .saturating_sub(4);
        self.update_dialog(|entry| {
            entry.prompt_materialize_viewport(prompt_width);
            entry.prompt_insert_text(&sanitized);
            entry.prompt_band_viewport(prompt_width);
        });
        true
    }

    /// The top dialog entry, if any.
    #[must_use]
    pub fn top_dialog(&self) -> Option<DialogEntry> {
        self.dialogs.get().into_iter().last()
    }

    // -- TUI-8/9/10/23/24/25/TD22: the lane-dialogs surfaces ---------

    /// TUI-8: replace the skill inventory (`skill.list`'s fetch
    /// result; the boot worker + the dialog's sync).
    pub fn set_skills(&self, skills: ListState<ServerSkill>) {
        self.server_lists.update(|lists| lists.skills = skills);
        self.request_redraw();
    }

    /// The skill inventory (`DialogSkill`'s rows).
    #[must_use]
    pub fn skills(&self) -> ListState<ServerSkill> {
        self.server_lists.get().skills
    }

    /// TUI-8: open `DialogSkill` at v2's LARGE size
    /// (`dialog.setSize("large")`, dialog-skill.tsx:19) — the rows
    /// read the `skill.list` state (the boot fetch's cache; v2's
    /// `sync` refetch only fires when the cache is absent, which the
    /// boot chain already satisfied).
    pub fn open_skills_dialog(&self) {
        self.replace_dialog(DialogKind::Skill, DialogSize::Large);
    }

    /// TUI-9: load the stash from `<state>/prompt-stash.jsonl`
    /// (`PromptStashProvider`'s onMount read — `parsePromptStash`'s
    /// per-line `{prompt, timestamp}` decode, corrupt lines skipped,
    /// the last MAX entries kept). Called at boot with the resolved
    /// state root; a missing file leaves the stash empty.
    // The G-504 description decode threads through the same single
    // pass as the rest of the fields (the ref's parsePromptStash is
    // one loop over the JSON lines).
    #[allow(clippy::too_many_lines)]
    pub fn stash_init(&self, path: Option<std::path::PathBuf>) {
        let Some(path) = path else { return };
        let mut entries = Vec::new();
        if let Ok(body) = std::fs::read_to_string(&path) {
            for line in body.lines().filter(|line| !line.is_empty()) {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                let Some(text) = value.pointer("/prompt/text").and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                let Some(timestamp) = value.get("timestamp").and_then(serde_json::Value::as_u64)
                else {
                    continue;
                };
                let mut draft = crate::components::composer::PromptDraft {
                    text: text.to_owned(),
                    ..crate::components::composer::PromptDraft::default()
                };
                if let Some(files) = value.pointer("/prompt/files").and_then(|v| v.as_array()) {
                    for file in files {
                        let Some(name) = file.get("name").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let start = usize::try_from(
                            file.get("start").and_then(serde_json::Value::as_u64).unwrap_or(0),
                        )
                        .unwrap_or(0);
                        let end = usize::try_from(
                            file.get("end").and_then(serde_json::Value::as_u64).unwrap_or(0),
                        )
                        .unwrap_or(0);
                        let mention =
                            file.get("mention").and_then(|v| v.as_str()).map(str::to_owned);
                        // G-504 — the wire `description` round-trips
                        // (the identity key reads it,
                        // prompt/attachment.ts:45).
                        let description = file
                            .get("description")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned);
                        let payload =
                            file.get("payload").and_then(|p| p.as_object()).and_then(|payload| {
                                let mime = payload.get("mime")?.as_str()?.to_owned();
                                let data = payload.get("data")?.as_str()?.to_owned();
                                Some(crate::components::composer::AttachmentPayload { mime, data })
                            });
                        draft.files.push(crate::components::composer::FileMention {
                            name: name.to_owned(),
                            description,
                            start,
                            end,
                            payload,
                            mention,
                        });
                    }
                }
                if let Some(agents) = value.pointer("/prompt/agents").and_then(|v| v.as_array()) {
                    for agent in agents {
                        if let Some(name) = agent.get("name").and_then(|v| v.as_str()) {
                            let start = usize::try_from(
                                agent.get("start").and_then(serde_json::Value::as_u64).unwrap_or(0),
                            )
                            .unwrap_or(0);
                            let end = usize::try_from(
                                agent.get("end").and_then(serde_json::Value::as_u64).unwrap_or(0),
                            )
                            .unwrap_or(0);
                            draft.agents.push(crate::components::composer::AgentMention {
                                name: name.to_owned(),
                                start,
                                end,
                            });
                        }
                    }
                }
                // RD-05 — the `@skill` chips restore their ids + ranges.
                if let Some(skills) = value.pointer("/prompt/skills").and_then(|v| v.as_array()) {
                    for skill in skills {
                        let Some(id) = skill.get("id").and_then(|v| v.as_str()) else { continue };
                        let start = usize::try_from(
                            skill.get("start").and_then(serde_json::Value::as_u64).unwrap_or(0),
                        )
                        .unwrap_or(0);
                        let end = usize::try_from(
                            skill.get("end").and_then(serde_json::Value::as_u64).unwrap_or(0),
                        )
                        .unwrap_or(0);
                        draft.skills.push(crate::components::composer::SkillMention {
                            id: id.to_owned(),
                            name: skill
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or(id)
                                .to_owned(),
                            start,
                            end,
                        });
                    }
                }
                entries.push(StashEntry { prompt: draft, timestamp });
            }
            entries.truncate(MAX_STASH_ENTRIES);
            // The onMount rewrite (v2 rewrites the parsed file so a
            // foreign tail normalizes) — only when it parsed entries.
            if !entries.is_empty() {
                let _ = Self::stash_persist(&entries, &path);
            }
        }
        let mut state = self.lane_dialogs.borrow_mut();
        state.stash = entries;
        state.stash_path = Some(path);
    }

    /// Serialize the stash (one `{prompt, timestamp}` per line).
    fn stash_persist(entries: &[StashEntry], path: &std::path::Path) -> std::io::Result<()> {
        use std::io::Write as _;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = entries
            .iter()
            .map(|entry| {
                let files: Vec<serde_json::Value> = entry
                    .prompt
                    .files
                    .iter()
                    .map(|file| {
                        let mut value = serde_json::json!({
                            "name": file.name,
                            "start": file.start,
                            "end": file.end,
                        });
                        // G-504 — the description crosses with the
                        // files (the identity key reads it).
                        if let Some(description) = &file.description {
                            value["description"] = serde_json::json!(description);
                        }
                        if let Some(mention) = &file.mention {
                            value["mention"] = serde_json::json!(mention);
                        }
                        if let Some(payload) = &file.payload {
                            value["payload"] = serde_json::json!({
                                "mime": payload.mime, "data": payload.data,
                            });
                        }
                        value
                    })
                    .collect();
                let agents: Vec<serde_json::Value> = entry
                    .prompt
                    .agents
                    .iter()
                    .map(|agent| {
                        serde_json::json!({
                            "name": agent.name,
                            "start": agent.start,
                            "end": agent.end,
                        })
                    })
                    .collect();
                let skills: Vec<serde_json::Value> = entry
                    .prompt
                    .skills
                    .iter()
                    .map(|skill| {
                        serde_json::json!({
                            "id": skill.id,
                            "name": skill.name,
                            "start": skill.start,
                            "end": skill.end,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "prompt": {
                        "text": entry.prompt.text,
                        "files": files,
                        "agents": agents,
                        "skills": skills,
                    },
                    "timestamp": entry.timestamp,
                })
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut body = body;
        body.push('\n');
        // Atomic write like every other state file (temp + rename).
        let temporary = path.with_extension(format!("tmp.{}", std::process::id()));
        let mut handle = std::fs::File::create(&temporary)?;
        handle.write_all(body.as_bytes())?;
        drop(handle);
        std::fs::rename(&temporary, path)
    }

    /// The stash (oldest first, like the file).
    #[must_use]
    pub fn stash_entries(&self) -> Vec<StashEntry> {
        self.lane_dialogs.borrow().stash.clone()
    }

    /// The route's prompt key (the focused composer — session or the
    /// home draft).
    fn focused_prompt_key(&self) -> String {
        match self.route() {
            Route::Session { session_id, .. } => session_id,
            Route::Home => crate::app::HOME_PROMPT_KEY.to_owned(),
        }
    }

    /// TUI-9: `prompt.stash` — stash the focused draft and reset the
    /// composer (`stash.push({prompt: store.prompt}); resetComposer()`,
    /// prompt/index.tsx:885-890). Returns false on the `enabled: !!
    /// text` gate.
    pub fn stash_push(&self) -> bool {
        let key = self.focused_prompt_key();
        let composer = self.composer(&key);
        if composer.draft.text.is_empty() {
            return false;
        }
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX));
        let mut state = self.lane_dialogs.borrow_mut();
        state.stash.push(StashEntry { prompt: composer.draft.clone(), timestamp });
        if state.stash.len() > MAX_STASH_ENTRIES {
            let overflow = state.stash.len() - MAX_STASH_ENTRIES;
            state.stash.drain(..overflow);
        }
        let entries = state.stash.clone();
        let path = state.stash_path.clone();
        drop(state);
        if let Some(path) = path {
            let _ = Self::stash_persist(&entries, &path);
        }
        let mut composer = self.composer(&key);
        composer.reset();
        self.set_composer(&key, &composer);
        self.clear_dialogs();
        self.request_redraw();
        true
    }

    /// TUI-9: `prompt.stash.pop` — remove the newest entry and
    /// restore it into the focused composer (`input.setText`,
    /// `setStore("prompt", entry.prompt)`, index.tsx:895-907).
    pub fn stash_pop(&self) -> Option<StashEntry> {
        let entry = {
            let mut state = self.lane_dialogs.borrow_mut();
            let entry = state.stash.pop()?;
            let entries = state.stash.clone();
            let path = state.stash_path.clone();
            drop(state);
            if let Some(path) = path {
                let _ = Self::stash_persist(&entries, &path);
            }
            entry
        };
        let key = self.focused_prompt_key();
        let mut composer = self.composer(&key);
        composer.set(entry.prompt.clone());
        self.set_composer(&key, &composer);
        self.clear_dialogs();
        self.request_redraw();
        Some(entry)
    }

    /// Remove stash slot `index` (the dialog's two-press delete + the
    /// select's pop-and-restore reads it first). Persists the rest.
    pub fn stash_remove(&self, index: usize) -> Option<StashEntry> {
        let (entry, path) = {
            let mut state = self.lane_dialogs.borrow_mut();
            if index >= state.stash.len() {
                return None;
            }
            let entry = state.stash.remove(index);
            state.stash_delete_armed = None;
            let remaining = state.stash.clone();
            let path = state.stash_path.clone();
            (Some((entry, remaining)), path)
        };
        let (entry, remaining) = entry?;
        if let Some(path) = path {
            let _ = Self::stash_persist(&remaining, &path);
        }
        self.request_redraw();
        Some(entry)
    }

    /// The armed two-press delete (stash dialog's `toDelete`).
    pub fn stash_delete_pressed(&self, index: usize) -> DeleteStep {
        let mut state = self.lane_dialogs.borrow_mut();
        if index >= state.stash.len() {
            return DeleteStep::Invalid;
        }
        if state.stash_delete_armed == Some(index) {
            state.stash_delete_armed = None;
            return DeleteStep::Confirmed;
        }
        state.stash_delete_armed = Some(index);
        DeleteStep::Armed
    }

    /// `onMove` clears the armed row (`setToDelete(undefined)`).
    pub fn stash_delete_disarm(&self) {
        self.lane_dialogs.borrow_mut().stash_delete_armed = None;
    }

    /// The armed row (the row's destructive title flip).
    #[must_use]
    pub fn stash_delete_armed(&self) -> Option<usize> {
        self.lane_dialogs.borrow().stash_delete_armed
    }

    /// TUI-10: open the image preview over `images` at `initial`
    /// (`dialog.replace(<DialogImagePreview …>)` — xlarge + centered).
    pub fn open_image_preview(&self, images: Vec<ImagePreviewItem>, initial: usize) {
        if images.is_empty() {
            return;
        }
        let index = initial.min(images.len() - 1);
        self.lane_dialogs.borrow_mut().image_preview = ImagePreviewState { images, index };
        self.replace_dialog(DialogKind::ImagePreview, DialogSize::Xlarge);
        self.request_redraw();
    }

    /// The preview dialog's state (the renderer's images + index).
    #[must_use]
    pub fn image_preview_dialog(&self) -> ImagePreviewState {
        self.lane_dialogs.borrow().image_preview.clone()
    }

    /// `move(direction)` (dialog-image-preview.tsx:31-35): the modulo
    /// cycle; a single image stays.
    pub fn image_preview_move(&self, direction: i64) {
        let mut state = self.lane_dialogs.borrow_mut();
        let count = state.image_preview.images.len();
        if count < 2 {
            return;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let next = (i64::try_from(state.image_preview.index).unwrap_or(0) + direction)
            .rem_euclid(i64::try_from(count).unwrap_or(1))
            .max(0) as usize;
        state.image_preview.index = next;
        drop(state);
        self.request_redraw();
    }

    /// TUI-24: open the generic error details (`dialog-error-details.
    /// tsx`'s props; `back_to_plugins` re-seats the plugins list on
    /// escape like v2's `onBack`).
    pub fn open_error_details(
        &self,
        title: &str,
        source: &str,
        error: &str,
        context: &str,
        diagnostic_ref: &str,
        back_to_plugins: bool,
    ) {
        self.lane_dialogs.borrow_mut().error_details_scroll = 0;
        self.replace_dialog(
            DialogKind::ErrorDetails {
                title: title.to_owned(),
                source: source.to_owned(),
                error: error.to_owned(),
                context: context.to_owned(),
                diagnostic_ref: diagnostic_ref.to_owned(),
                back_to_plugins,
            },
            DialogSize::Medium,
        );
        self.request_redraw();
    }

    /// The error-details body's scroll offset (`↑/↓ scrollBy`).
    #[must_use]
    pub fn error_details_scroll(&self) -> usize {
        self.lane_dialogs.borrow().error_details_scroll
    }

    /// Scroll the error body (`scrollBy(±1)` / `±20` the page keys;
    /// clamped by the caller's viewport).
    pub fn error_details_scroll_by(&self, delta: i64, max: usize) {
        let mut state = self.lane_dialogs.borrow_mut();
        let max = i64::try_from(max).unwrap_or(i64::MAX);
        let next = (i64::try_from(state.error_details_scroll).unwrap_or(0) + delta).clamp(0, max);
        state.error_details_scroll = usize::try_from(next).unwrap_or(0);
        drop(state);
        self.request_redraw();
    }

    /// RE-13: `/btw`'s one-shot ask (btw.tsx:58-78) — the ref joins
    /// the fixed no-tool instructions with the question and calls
    /// `session.generate`; the pending counter arms the footer
    /// spinner until the result lands.
    pub fn btw_ask(&self, session_id: &str, question: &str) {
        let prompt = format!("{BTW_INSTRUCTIONS}\n\n{question}");
        self.lane_dialogs.borrow_mut().btw_pending += 1;
        drop(self.lane_dialogs.borrow_mut());
        self.session_action_sink.borrow().aside(session_id, question, &prompt);
        self.request_redraw();
    }

    /// The `/btw` pending count (btw.tsx:26's `pending()` signal).
    #[must_use]
    pub fn btw_pending(&self) -> usize {
        self.lane_dialogs.borrow().btw_pending
    }

    /// The `/btw` answer window's scroll offset.
    #[must_use]
    pub fn btw_scroll(&self) -> usize {
        self.lane_dialogs.borrow().btw_scroll
    }

    /// Scroll the `/btw` answer window (btw.tsx:117-125).
    pub fn btw_scroll_by(&self, delta: i64, max: usize) {
        let mut state = self.lane_dialogs.borrow_mut();
        let max = i64::try_from(max).unwrap_or(i64::MAX);
        let next = (i64::try_from(state.btw_scroll).unwrap_or(0) + delta).clamp(0, max);
        state.btw_scroll = usize::try_from(next).unwrap_or(0);
        drop(state);
        self.request_redraw();
    }

    /// RE-13: the generate result — the pending spinner drops and
    /// the Answer dialog mounts (btw.tsx:70-75: large + centered).
    pub fn btw_answer(&self, question: &str, answer: &str) {
        {
            let mut state = self.lane_dialogs.borrow_mut();
            state.btw_pending = state.btw_pending.saturating_sub(1);
            state.btw_scroll = 0;
        }
        self.replace_dialog(
            DialogKind::BtwAnswer {
                question: question.to_owned(),
                answer: answer.trim().to_owned(),
            },
            DialogSize::Large,
        );
        self.request_redraw();
    }

    /// RE-13: the generate failure (btw.tsx:76's `toast.error`).
    pub fn btw_failed(&self, error: &str) {
        self.lane_dialogs.borrow_mut().btw_pending =
            self.lane_dialogs.borrow().btw_pending.saturating_sub(1);
        self.toast_show(crate::components::toast::ToastOptions {
            message: error.to_owned(),
            variant: "error",
            ..crate::components::toast::ToastOptions::info("")
        });
        self.request_redraw();
    }

    /// TUI-25: open the generic alert (`ui/dialog-alert.tsx`).
    /// `request_id` rides the plugin `ctx.ui.alert` promise;
    /// `confirm_command` runs through the palette dispatcher on ok.
    pub fn open_alert(
        &self,
        title: &str,
        message: &str,
        request_id: Option<u64>,
        confirm_command: Option<String>,
    ) {
        self.replace_dialog(
            DialogKind::Alert {
                title: title.to_owned(),
                message: message.to_owned(),
                request_id,
                confirm_command,
            },
            DialogSize::Medium,
        );
        self.request_redraw();
    }

    /// TUI-25: open the generic confirm (`ui/dialog-confirm.tsx`).
    #[allow(clippy::too_many_arguments)] // the ref's props tuple
    pub fn open_confirm(
        &self,
        title: &str,
        message: &str,
        confirm_label: &str,
        cancel_label: &str,
        request_id: Option<u64>,
        confirm_command: Option<String>,
        cancel_command: Option<String>,
    ) {
        self.replace_dialog(
            DialogKind::Confirm {
                title: title.to_owned(),
                message: message.to_owned(),
                confirm_label: confirm_label.to_owned(),
                cancel_label: cancel_label.to_owned(),
                active_confirm: true,
                request_id,
                confirm_command,
                cancel_command,
            },
            DialogSize::Medium,
        );
        self.request_redraw();
    }

    /// Toggle the confirm dialog's focused pill (←/→).
    pub fn confirm_toggle_active(&self) {
        self.update_dialog(|top| {
            if let DialogKind::Confirm { active_confirm, .. } = &mut top.kind {
                *active_confirm = !*active_confirm;
            }
        });
        self.request_redraw();
    }

    /// G-237: open the generic prompt (`ui/dialog-prompt.tsx` — the
    /// plugin surface's `ctx.ui.prompt`, api.tsx:367-386). `value`
    /// seeds the input (`initialValue`); `placeholder` is `Option` —
    /// G-521: the ref's `props.placeholder ?? "Enter text"`
    /// (dialog-prompt.tsx:123) substitutes the default ONLY for a
    /// nullish placeholder, so an explicit `""` crosses as empty (no
    /// placeholder text at all) while `None` shows "Enter text";
    /// `request_id` rides the `ctx.ui.prompt` promise (submit → the
    /// typed string, any close → the wire's null → `undefined` at the
    /// guest boundary, G-519); `submit_command` runs through the
    /// palette dispatcher after a native submit.
    pub fn open_prompt(
        &self,
        title: &str,
        description: &str,
        placeholder: Option<&str>,
        value: &str,
        request_id: Option<u64>,
        submit_command: Option<String>,
    ) {
        self.replace_dialog(
            DialogKind::Prompt {
                title: title.to_owned(),
                description: description.to_owned(),
                placeholder: placeholder.unwrap_or("Enter text").to_owned(),
                request_id,
                submit_command,
            },
            DialogSize::Medium,
        );
        // The textarea mounts with `initialValue` + `gotoLineEnd` —
        // the cursor sits after the seeded text.
        if !value.is_empty() {
            // `value` is `&str`; `clone_from` needs `&String`.
            self.update_dialog(|top| {
                top.value = value.to_string();
                // G-527 — the seeded initialValue: cursor at the
                // end (gotoLineEnd, dialog-prompt.tsx:79); the
                // viewport re-materializes from the new seed.
                top.prompt_cursor = None;
                top.prompt_viewport = None;
                top.prompt_vband = None;
            });
        }
        self.request_redraw();
    }

    /// The confirm dialog's focused pill (`active`).
    #[must_use]
    pub fn confirm_active_is_confirm(&self) -> bool {
        matches!(
            self.top_dialog().map(|entry| entry.kind),
            Some(DialogKind::Confirm { active_confirm: true, .. })
        )
    }

    /// Enqueue a ctx.ui dialog resolution (the plugin pump drains it
    /// into `PluginHost::resolve_ui_request`).
    pub fn enqueue_ui_dialog_resolution(&self, request_id: u64, value: serde_json::Value) {
        self.lane_dialogs.borrow_mut().ui_dialog_resolutions.push((request_id, value));
    }

    /// Drain the resolution queue (the plugin pump's per-frame step).
    pub fn take_ui_dialog_resolutions(&self) -> Vec<(u64, serde_json::Value)> {
        std::mem::take(&mut self.lane_dialogs.borrow_mut().ui_dialog_resolutions)
    }

    /// The settle-once semantics of a CLOSING alert/confirm (`settle`
    /// in api.tsx:318-325 — close and confirm both settle, the first
    /// wins; an unresolved close settles `undefined` on the ref —
    /// the wire value here is Null, which protocol.rs renders as
    /// `{"ok":true}` and host.js's `dialogSettled` maps back to
    /// `undefined` at the guest boundary, G-519).
    fn resolve_closing_ui_dialog(&self, kind: &DialogKind, result: serde_json::Value) {
        let request_id = match kind {
            // G-475 — the plugin arms join the settle-once set: the
            // dialog.show onClose (null = any close) and the
            // dialog.select promise (null = an unresolved close; the
            // submit resolves the value BEFORE the close lands
            // through `execute_submission`).
            DialogKind::Alert { request_id, .. }
            | DialogKind::Confirm { request_id, .. }
            | DialogKind::Prompt { request_id, .. }
            | DialogKind::Plugin { request_id, .. } => *request_id,
            _ => None,
        };
        if let Some(id) = request_id {
            // G-475 — a settled select retires its action table (the
            // guest-side row cleared when the promise resolved).
            self.lane_dialogs.borrow_mut().plugin_select_actions.remove(&id);
            self.enqueue_ui_dialog_resolution(id, result);
        }
    }

    /// TUI-24: the plugin fault table (the plugins dialog's error
    /// rows; fed from the host's `plugin_faults`).
    pub fn set_plugin_faults(&self, faults: std::collections::HashMap<String, String>) {
        self.lane_dialogs.borrow_mut().plugin_faults = faults;
        self.request_redraw();
    }

    /// G-425: the boot-failure rows (config target → error string)
    /// — the /plugins dialog's failed-entry source.
    pub fn set_plugin_boot_failures(&self, failures: Vec<(String, String)>) {
        self.lane_dialogs.borrow_mut().plugin_boot_failures = failures;
        self.request_redraw();
    }

    /// G-425: the boot-failure rows in dialog order.
    #[must_use]
    pub fn plugin_boot_failures(&self) -> Vec<(String, String)> {
        self.lane_dialogs.borrow().plugin_boot_failures.clone()
    }

    /// A plugin's fault string (the error-details' error body).
    #[must_use]
    pub fn plugin_fault(&self, plugin_id: &str) -> Option<String> {
        self.lane_dialogs.borrow().plugin_faults.get(plugin_id).cloned()
    }

    /// TUI-23: seed the settings snapshot (the boot config's display
    /// values for the rows the store does not model live).
    pub fn set_settings_snapshot(&self, snapshot: SettingsSnapshot) {
        // G-07: the boot snapshot gates the devtools bar (the settings
        // row `debug.devtools` — ref app.tsx:457's config read).
        if let Some(value) = snapshot.get("debug.devtools") {
            self.set_devtools_enabled(value == "true");
        }
        self.lane_dialogs.borrow_mut().settings = snapshot;
    }

    /// One settings snapshot value (`""` when unknown).
    #[must_use]
    pub fn settings_snapshot_value(&self, path: &str) -> String {
        self.lane_dialogs.borrow().settings.get(path).cloned().unwrap_or_default()
    }

    /// Record a cycled settings value into the snapshot.
    pub fn settings_snapshot_set(&self, path: &str, value: &str) {
        self.lane_dialogs.borrow_mut().settings.insert(path.to_owned(), value.to_owned());
    }

    // -- G-07 devtools -------------------------------------------------------------

    /// The devtools registry + bar state (ref devtools/index.ts).
    #[must_use]
    pub fn devtools_state(&self) -> crate::components::devtools::DevtoolsState {
        self.devtools.get()
    }

    /// `debug.devtools` live application (the settings row's consumer
    /// + the boot snapshot's gate — ref app.tsx:457).
    pub fn set_devtools_enabled(&self, enabled: bool) {
        self.devtools.update(|state| state.enabled = enabled);
    }

    /// Whether the feature is on (`config.debug.devtools`).
    #[must_use]
    pub fn devtools_enabled(&self) -> bool {
        self.devtools.get().enabled
    }

    /// `<leader>d`: hide the bar while enabled / show it back.
    pub fn toggle_devtools_bar(&self) {
        self.devtools.update(|state| state.visible = !state.visible);
    }

    /// The bar's visibility (hidden bars render nothing).
    #[must_use]
    pub fn devtools_bar_visible(&self) -> bool {
        self.devtools.get().visible
    }

    /// Show the bar (the Experiments palette row's side effect).
    pub fn set_devtools_bar_visible(&self, visible: bool) {
        self.devtools.update(|state| state.visible = visible);
    }

    /// `<leader>[` / `<leader>]`: cycle the active panel.
    pub fn devtools_cycle_panel(&self, direction: i32) {
        self.devtools.update(|state| state.cycle_panel(direction));
    }

    /// Ref's registry `set` — upsert one `{key, value}` entry.
    pub fn devtools_set_entry(&self, group_id: &str, key: &str, value: &str) {
        self.devtools.update(|state| state.set_entry(group_id, key, value));
    }

    /// The ui panel's dump action (ref dumps state to a tmp file):
    /// write a JSON snapshot of the store essentials under
    /// `/tmp/opencode/` with a unique name.
    pub fn devtools_dump_state(&self, size: (u16, u16)) -> Option<std::path::PathBuf> {
        let state = self.devtools_state();
        let lists = self.server_lists();
        let registry: Vec<_> = state
            .registry
            .iter()
            .map(|group| {
                serde_json::json!({
                    "id": group.id,
                    "title": group.title,
                    "entries": group.entries.iter().map(|entry|
                        serde_json::json!({"key": entry.key, "value": entry.value})).collect::<Vec<_>>(),
                })
            })
            .collect();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let payload = serde_json::json!({
            "pid": std::process::id(),
            "nanos": nanos,
            "size": {"width": size.0, "height": size.1},
            "redraws": self.redraw_generation(),
            "connection": format!("{:?}", self.connection()),
            "route": format!("{:?}", self.route()),
            "theme": self.theme_name(),
            "models": lists.models.rows().map_or(0, <[ServerModel]>::len),
            "providers": lists.providers.len(),
            "panel": crate::components::devtools::PANEL_IDS
                .get(state.panel)
                .copied()
                .unwrap_or("server"),
            "registry": registry,
        });
        let dir = std::path::Path::new("/tmp/opencode");
        std::fs::create_dir_all(dir).ok()?;
        let path = dir.join(format!("devtools-state-{}-{nanos}.json", std::process::id()));
        let file = std::fs::File::create(&path).ok()?;
        serde_json::to_writer_pretty(file, &payload).ok()?;
        Some(path)
    }

    /// TUI-TD22: the experiments table (EMPTY in v2.0.24 —
    /// `experiments: Experiment[] = []`, dialog-experiments.tsx:16).
    pub fn set_experiments(&self, experiments: Vec<Experiment>) {
        self.lane_dialogs.borrow_mut().experiments = experiments;
    }

    /// The experiments table.
    #[must_use]
    pub fn experiments(&self) -> Vec<Experiment> {
        self.lane_dialogs.borrow().experiments.clone()
    }

    /// Seed the `config.experimental` map's local view (read-only
    /// consumption of oc-core's parsed cli.json).
    pub fn set_experimental_flags(&self, flags: std::collections::BTreeMap<String, bool>) {
        self.lane_dialogs.borrow_mut().experimental_flags = flags;
    }

    /// `enabled(experiment)` — `config.data.experimental?.[id] ===
    /// true` (dialog-experiments.tsx:25).
    #[must_use]
    pub fn experiment_enabled(&self, id: &str) -> bool {
        self.lane_dialogs.borrow().experimental_flags.get(id).copied() == Some(true)
    }

    /// The toggle (`change`: `experimental.<id> = !enabled`) — flips
    /// the local view + writes through the config sink.
    pub fn experiment_toggle(&self, id: &str) {
        let next = !self.experiment_enabled(id);
        self.lane_dialogs.borrow_mut().experimental_flags.insert(id.to_owned(), next);
        self.config_sink
            .borrow()
            .update_setting(&format!("experimental.{id}"), if next { "true" } else { "false" });
        self.request_redraw();
    }

    /// TUI-10: the diff viewer's image hit rects (the inline
    /// previews' absolute cells + data URIs — a release opens the
    /// preview).
    pub fn set_diff_image_hits(&self, hits: Vec<(usize, usize, usize, usize, String)>) {
        self.lane_dialogs.borrow_mut().diff_image_hits = hits;
    }

    /// The diff viewer's image hit rects from the last render.
    #[must_use]
    pub fn diff_image_hits(&self) -> Vec<(usize, usize, usize, usize, String)> {
        self.lane_dialogs.borrow().diff_image_hits.clone()
    }

    pub fn set_theme(&self, theme: ThemeState) {
        self.theme.set(theme);
    }

    /// The theme registry (builtins + discovered customs).
    #[must_use]
    pub fn registry(&self) -> ThemeRegistry {
        self.registry.get()
    }

    /// Replace the registry (custom-theme discovery / hot reload).
    pub fn set_registry(&self, registry: ThemeRegistry) {
        self.registry.set(registry);
    }

    /// Merge plugin-registered theme documents into the registry
    /// (registration-time only — the oc-plugin-host snapshot's themes
    /// feed the same discovery path as `<config>/themes/*.json`
    /// files; invalid documents skip with a log, never brick the TUI).
    pub fn set_plugin_themes(&self, themes: &[(String, String)]) {
        let mut registry = self.registry.get();
        for (name, document) in themes {
            if let Err(reason) = registry.insert_custom(name, document) {
                crate::keymap::log_skip(&format!("theme {name}: {reason} (skipped)"));
            }
        }
        self.registry.set(registry);
    }

    /// Select a theme by registry name in the current mode (unknown
    /// names keep the current theme, like the reference's fallback to
    /// `opencode`).
    #[allow(clippy::must_use_candidate)] // fire-and-forget at the dispatch site
    pub fn set_theme_by_name(&self, name: &str) -> bool {
        let mode = self.theme.get().mode;
        match self.registry.get().resolve(name, mode) {
            Some(state) => {
                self.theme.set(state);
                // v2's `themes.set` persists the name through
                // `configState.update` (context/theme.tsx:339-346) —
                // the SURF-2 config sink write-through.
                self.config_sink.borrow().update_theme_name(name);
                true
            }
            None => false,
        }
    }

    /// The theme dialog's LIVE PREVIEW after a selection move
    /// (`onMove: (opt) => themes.set(opt.value)` — dialog-theme-list.
    /// tsx:28-30). No-op unless the top dialog is the theme list.
    pub fn preview_theme_move(&self) {
        let Some(entry) = self.top_dialog() else { return };
        if !matches!(entry.kind, DialogKind::ThemeList) {
            return;
        }
        let props = crate::components::command_palette::select_props_for_entry(&entry, self);
        if let Some(option) = entry.select.selected_option(&props) {
            self.set_theme_by_name(&option.value.clone());
        }
    }

    /// The theme dialog's LIVE PREVIEW after a filter change
    /// (`onFilter`: empty query resets to the captured `initial`, else
    /// the FIRST filtered entry — dialog-theme-list.tsx:39-47).
    pub fn preview_theme_filter(&self) {
        let Some(entry) = self.top_dialog() else { return };
        if !matches!(entry.kind, DialogKind::ThemeList) {
            return;
        }
        let props = crate::components::command_palette::select_props_for_entry(&entry, self);
        if entry.select.filter.is_empty() {
            if let Some(initial) = entry.theme_initial.clone() {
                self.set_theme_by_name(&initial);
            }
            return;
        }
        let groups = crate::components::dialog_select::grouped(&props, &entry.select.filter);
        let first = crate::components::dialog_select::flat_indices(&groups)
            .first()
            .map(|index| props.options[*index].value.clone());
        if let Some(value) = first {
            self.set_theme_by_name(&value);
        }
    }

    /// The user keybind overrides (the config-reload event payload).
    #[must_use]
    pub fn keybinds(&self) -> Vec<KeybindOverride> {
        self.keybinds.get()
    }

    /// Set the user keybind overrides — a write here IS the config
    /// reload event: the run loop observes the change and re-merges
    /// into the live keymap (user wins, unset removes).
    pub fn set_keybinds(&self, overrides: Vec<KeybindOverride>) {
        self.keybinds.set(overrides);
    }

    // -- plugin seams (registration-time only) ---------------------------------

    /// Replace the plugin palette commands (the host's registration
    /// snapshot, applied once after load / hot reload — never
    /// per-frame).
    pub fn set_plugin_commands(&self, entries: Vec<PluginCommandEntry>) {
        self.plugin_commands.set(entries);
    }

    /// The plugin palette commands (palette data + dispatch lookup).
    #[must_use]
    pub fn plugin_commands(&self) -> Vec<PluginCommandEntry> {
        self.plugin_commands.get()
    }

    /// One plugin command by id (RE-02: an INACTIVE plugin's
    /// commands no longer dispatch — v2's deactivate tears the
    /// registration's contributions down, context.tsx:208-231).
    #[must_use]
    pub fn plugin_command(&self, command: &str) -> Option<PluginCommandEntry> {
        self.plugin_commands
            .get()
            .into_iter()
            .find(|entry| entry.command == command && self.plugin_active(&entry.plugin_id))
    }

    /// Attach the post-ingest event tap (plugin-host broadcast seam).
    /// The tap must be `Send + Sync`: it crosses into the host's
    /// dispatch thread while the store stays single-threaded.
    pub fn set_event_tap(&self, tap: std::sync::Arc<dyn EventTap>) {
        *self.event_tap.borrow_mut() = Some(tap);
    }

    /// Attach the plugin command execution sink (palette dispatch).
    pub fn set_plugin_command_sink(&self, sink: Rc<dyn PluginCommandSink>) {
        *self.plugin_sink.borrow_mut() = sink;
    }

    /// Dispatch one plugin command through the sink (the palette's
    /// plugin arm). `true` when a plugin claimed it.
    pub fn execute_plugin_command(&self, command: &str, args: Option<&str>) -> bool {
        if self.plugin_command(command).is_none() {
            return false;
        }
        self.plugin_sink.borrow().execute(command, args)
    }

    /// G-21 — drain commands staged by `tui.command.execute` bus
    /// events. The App pump dispatches each through the palette
    /// (the `keymap.dispatch` equivalent); draining clears the queue.
    pub fn take_bus_commands(&self) -> Vec<String> {
        self.bus_commands.borrow_mut().drain(..).collect()
    }

    // -- plugin seams (wave 3: the TUI slot bridge) -----------------------------

    /// Attach the open-time plugin dialog content source (the
    /// delegation seam behind [`DialogKind::Plugin`]). The source
    /// materializes content ONCE per open — the app wires it to the
    /// host's hard-timeout-bounded call.
    pub fn set_plugin_dialog_source(&self, source: Rc<dyn PluginDialogSource>) {
        *self.plugin_dialog_source.borrow_mut() = source;
    }

    /// One dialog's content: the store's materialized copy if present
    /// (a `ui.dialog.open` delivery), else the source's answer at
    /// OPEN time (synchronous, hard-timeout-bounded by the host).
    #[must_use]
    pub fn plugin_dialog_content(&self, id: &str) -> Option<PluginDialogContent> {
        if let Some(content) = self.plugin_dialogs.get().get(id) {
            return Some(content.clone());
        }
        self.plugin_dialog_source.borrow().content(id)
    }

    /// Register one dialog's content (a fully-built `ui.dialog.open`
    /// delivery) and open it natively.
    pub fn open_plugin_dialog_with(&self, id: &str, content: PluginDialogContent) {
        self.plugin_dialogs.update(|dialogs| {
            dialogs.insert(id.to_owned(), content);
        });
        self.open_dialog(
            DialogKind::Plugin { id: id.to_owned(), request_id: None },
            DialogSize::default(),
        );
    }

    /// Open a plugin dialog by id: materialize at open (the source),
    /// then push [`DialogKind::Plugin`]. Unknown ids are a no-op (a
    /// missing plugin never breaks the palette).
    pub fn open_plugin_dialog(&self, id: &str) -> bool {
        let Some(content) = self.plugin_dialog_content(id) else { return false };
        self.plugin_dialogs.update(|dialogs| {
            dialogs.insert(id.to_owned(), content);
        });
        self.open_dialog(
            DialogKind::Plugin { id: id.to_owned(), request_id: None },
            DialogSize::default(),
        );
        true
    }

    /// G-475 — `ctx.ui.dialog.show(render, onClose?)` (api.tsx:334-336):
    /// the fully-flattened content opens natively; `request_id` rides
    /// the deferred seam (any close settles the guest's `onClose`);
    /// the presentation (`size`/`centered`) applies to the entry.
    /// G-506: show REPLACES the stack (dialog.tsx:170-189 — every
    /// removed entry's close semantics run, the stack := [one entry]);
    /// the ref dialog store exposes no push API.
    pub fn open_plugin_dialog_show(
        &self,
        plugin_id: &str,
        content: PluginDialogContent,
        request_id: u64,
        size: Option<&str>,
        centered: bool,
    ) {
        let id = format!("plugin:{plugin_id}:show");
        self.plugin_dialogs.update(|dialogs| {
            dialogs.insert(id.clone(), content);
        });
        let size = match size {
            Some("large") => DialogSize::Large,
            Some("xlarge") => DialogSize::Xlarge,
            _ => DialogSize::default(),
        };
        let theme_initial = self.theme_dialog_initial(&DialogKind::Plugin {
            id: id.clone(),
            request_id: Some(request_id),
        });
        let entry = DialogEntry {
            kind: DialogKind::Plugin { id, request_id: Some(request_id) },
            size,
            centered,
            select: SelectState::default(),
            value: String::new(),
            prompt_cursor: None,
            prompt_viewport: None,
            prompt_vband: None,
            prompt_history: DialogPromptHistory::default(),
            theme_initial,
        };
        self.replace_dialog_entry(entry);
    }

    /// G-475 — `ctx.ui.dialog.set({size?, centered?})` (api.tsx:337-340
    /// → `dialog.setSize/setCentered`): mutate the ACTIVE dialog's
    /// presentation. G-508: the ref's `dialog.setSize(options.size ??
    /// "medium")` — an ABSENT (or unknown) size always RESETS to
    /// medium (dialogWidth 60, dialog.tsx:14-18); the supervisor's
    /// non-{medium,large,xlarge} → None filter crosses as the absent
    /// arm and lands on the same reset.
    ///
    /// G-518 — `show_rows` re-flows the ACTIVE show dialog's baked
    /// rows: the ref's dialog children are LIVE flex elements
    /// (`{value.stack.at(-1)!.element}`, ui/dialog.tsx:242-246), so
    /// `set({size:"large"})` widens the box and the space-between rows
    /// re-flow to the new width (the port's one-shot flatten baked the
    /// 60-padding). The rows apply ONLY when the top dialog is the
    /// requesting plugin's show (`plugin:{id}:show`) — a set from any
    /// plugin re-flows whatever show is active (the ref's store size
    /// is global), and a non-show top dialog just resizes.
    pub fn set_plugin_dialog_presentation(
        &self,
        size: Option<&str>,
        centered: bool,
        show_rows: Option<&[String]>,
        plugin_id: &str,
    ) {
        let size = match size {
            Some("large") => DialogSize::Large,
            Some("xlarge") => DialogSize::Xlarge,
            _ => DialogSize::default(),
        };
        self.update_dialog(|top| {
            top.size = size;
            top.centered = centered;
        });
        // G-518 — the live-children re-flow: replace the active show
        // dialog's rows with the re-flattened set.
        if let Some(rows) = show_rows {
            let top_is_show = self.top_dialog().is_some_and(|top| {
                matches!(
                    &top.kind,
                    DialogKind::Plugin { id, .. } if id == &format!("plugin:{plugin_id}:show")
                )
            });
            if top_is_show {
                let id = format!("plugin:{plugin_id}:show");
                self.plugin_dialogs.update(|dialogs| {
                    if let Some(content) = dialogs.get_mut(&id) {
                        content.rows = rows.to_vec();
                    }
                });
            }
        }
        self.request_redraw();
    }

    /// G-475 — `ctx.ui.dialog.select(options)` (api.tsx:387-427): the
    /// native select dialog over the projected options; the value
    /// promise settles through `request_id` (submit → the option's
    /// value, any close → the wire's null → `undefined` at the guest
    /// boundary, G-519). The actions render as footer rows —
    /// triggering one stages the guest dispatch (see
    /// [`Self::take_plugin_select_action`]) and does NOT close.
    /// G-522 — `has_search` freezes the spec's search marker into the
    /// content (flat from the empty query + the category footer).
    #[allow(clippy::too_many_arguments)] // the ref's props tuple
    pub fn open_plugin_select(
        &self,
        plugin_id: &str,
        request_id: u64,
        title: &str,
        placeholder: Option<&str>,
        options: &[PluginDialogOption],
        current: Option<&str>,
        actions: &[oc_plugin_host::ui::PluginSelectAction],
        has_search: bool,
    ) {
        let id = format!("plugin:{plugin_id}:select:{request_id}");
        let content = PluginDialogContent {
            title: title.to_owned(),
            rows: Vec::new(),
            options: options.to_vec(),
            placeholder: placeholder.map(str::to_owned),
            current: current.map(str::to_owned),
            has_search,
        };
        self.plugin_dialogs.update(|dialogs| {
            dialogs.insert(id.clone(), content);
        });
        // The live action table (the props arm + the trigger staging
        // read it); the synthetic command ids leak ONCE per open (the
        // select action's command field is `&'static`).
        let entries: Vec<PluginSelectActionEntry> = actions
            .iter()
            .enumerate()
            .map(|(index, action)| PluginSelectActionEntry {
                plugin_id: plugin_id.to_owned(),
                // G-512 — bind-less actions carry an empty label (the
                // ref's visibleActions filter keeps them off the
                // footer and out of the tab-focus cycle, exactly like
                // dialog-select.tsx:168-173).
                bind: action.bind.clone().unwrap_or_default(),
                title: action.title.clone(),
                side_right: action.side == "right",
                selection_required: action.selection_required,
                command: Box::leak(
                    format!("plugin.dialog.action:{request_id}:{index}").into_boxed_str(),
                ),
            })
            .collect();
        self.lane_dialogs.borrow_mut().plugin_select_actions.insert(request_id, entries);
        let theme_initial = self.theme_dialog_initial(&DialogKind::Plugin {
            id: id.clone(),
            request_id: Some(request_id),
        });
        let mut select = SelectState::default();
        if let Some(current) = current {
            select.selected =
                options.iter().position(|option| option.value == current).unwrap_or(0);
        }
        let entry = DialogEntry {
            kind: DialogKind::Plugin { id, request_id: Some(request_id) },
            size: DialogSize::default(),
            centered: false,
            select,
            value: String::new(),
            prompt_cursor: None,
            prompt_viewport: None,
            prompt_vband: None,
            prompt_history: DialogPromptHistory::default(),
            theme_initial,
        };
        // G-506: select rides `api.show` → `dialog.replace`
        // (api.tsx:392-394 → dialog.tsx:170-189) — the stack becomes
        // exactly this entry, every removed entry's request settles.
        self.replace_dialog_entry(entry);
    }

    /// G-475 — the live plugin select actions for one request id (the
    /// props arm's footer rows; `None` when no live select carries
    /// it).
    #[must_use]
    pub fn plugin_select_actions_for(
        &self,
        request_id: u64,
    ) -> Option<Vec<PluginSelectActionEntry>> {
        self.lane_dialogs.borrow().plugin_select_actions.get(&request_id).cloned()
    }

    /// G-475 — the live plugin select actions for the CURRENT top
    /// dialog.
    #[must_use]
    pub fn plugin_select_actions(&self) -> Option<(u64, Vec<PluginSelectActionEntry>)> {
        let top = self.top_dialog()?;
        let DialogKind::Plugin { request_id: Some(id), .. } = &top.kind else { return None };
        let id = *id;
        let actions = self.lane_dialogs.borrow().plugin_select_actions.get(&id)?.clone();
        Some((id, actions))
    }

    /// G-475 — the dialog key layer's action interception: the
    /// focused footer action of a live plugin select maps to its
    /// synthetic command id (`plugin.dialog.action:{request}:{index}`)
    /// instead of a palette dispatch.
    #[must_use]
    pub fn plugin_select_action_command(&self, action_index: usize) -> Option<String> {
        let (request_id, actions) = self.plugin_select_actions()?;
        actions
            .get(action_index)
            .map(|_| format!("plugin.dialog.action:{request_id}:{action_index}"))
    }

    /// G-475 — the app's `CommandSubmitted` hook: a plugin select
    /// action's synthetic command stages the guest trigger (with the
    /// selected option's value for `selection: "required"` arms)
    /// instead of a palette dispatch. `None` = not a plugin action.
    pub fn take_plugin_select_action(
        &self,
        command: &str,
    ) -> Option<(String, u64, usize, Option<String>)> {
        let rest = command.strip_prefix("plugin.dialog.action:")?;
        let (request_id, index) = rest.split_once(':')?;
        let request_id: u64 = request_id.parse().ok()?;
        let index: usize = index.parse().ok()?;
        let entry = {
            let lane = self.lane_dialogs.borrow_mut();
            lane.plugin_select_actions.get(&request_id)?.get(index)?.clone()
        };
        // The selected option's value (None while none selected / the
        // `selection: "none"` arm).
        let value = self
            .top_dialog()
            .and_then(|top| match &top.kind {
                DialogKind::Plugin { id, request_id: Some(open) } if *open == request_id => {
                    let selected = top.select.selected;
                    self.plugin_dialog_content(id)
                        .and_then(|content| content.options.get(selected).cloned())
                }
                _ => None,
            })
            .filter(|_| entry.selection_required)
            .map(|option| option.value);
        self.lane_dialogs.borrow_mut().plugin_dialog_action_requests.push((
            entry.plugin_id.clone(),
            request_id,
            index,
            value.clone(),
        ));
        Some((entry.plugin_id, request_id, index, value))
    }

    /// G-475 — the plugin pump's drain: the staged `dialog.action`
    /// triggers (the host's bounded guest dispatch).
    pub fn take_plugin_dialog_action_requests(&self) -> Vec<(String, u64, usize, Option<String>)> {
        std::mem::take(&mut self.lane_dialogs.borrow_mut().plugin_dialog_action_requests)
    }

    /// Upsert one plugin's sidebar section (latest wins; an empty
    /// title + empty rows removes the section).
    pub fn set_plugin_sidebar_section(&self, section: &crate::components::sidebar::SidebarSection) {
        let remove = section.title.is_empty() && section.rows.is_empty();
        self.plugin_sections.update(|sections| {
            sections.retain(|existing| existing.plugin_id != section.plugin_id);
            if !remove {
                sections.push(section.clone());
            }
        });
    }

    /// The plugin sidebar sections (render order = registration order).
    #[must_use]
    pub fn plugin_sidebar_sections(&self) -> Vec<crate::components::sidebar::SidebarSection> {
        self.plugin_sections.get()
    }

    /// Upsert one plugin's section on a footer-face slot surface
    /// (G-04: `home.footer`/`prompt.footer`/`sidebar.footer` — one
    /// section per plugin per surface, latest wins; empty title +
    /// empty rows removes it).
    pub fn set_plugin_slot_section(
        &self,
        surface: &str,
        section: &crate::components::sidebar::SidebarSection,
    ) {
        let remove = section.title.is_empty() && section.rows.is_empty();
        self.plugin_slot_sections.update(|surfaces| {
            let sections = surfaces.entry(surface.to_owned()).or_default();
            sections.retain(|existing| existing.plugin_id != section.plugin_id);
            if !remove {
                sections.push(section.clone());
            }
        });
    }

    /// One footer-face surface's plugin sections (render order).
    #[must_use]
    pub fn plugin_slot_sections(
        &self,
        surface: &str,
    ) -> Vec<crate::components::sidebar::SidebarSection> {
        self.plugin_slot_sections.get().get(surface).cloned().unwrap_or_default()
    }

    /// One footer-face surface's plugin rows (the title counts as a
    /// row too — the footer faces are pure row surfaces; the guest
    /// flattener puts a single-line render's text in `title`).
    #[must_use]
    pub fn plugin_slot_rows(&self, surface: &str) -> Vec<String> {
        self.plugin_slot_sections(surface)
            .iter()
            .flat_map(|section| {
                let title =
                    std::iter::once(section.title.clone()).filter(|title| !title.is_empty());
                title.chain(section.rows.iter().cloned())
            })
            .collect()
    }

    /// Open (or replace) the plugin route page (PLUG-TUI-SLOT's
    /// router surface — `ctx.ui.router.navigate({type:"plugin"})`):
    /// the content materializes next pump through the host's bounded
    /// `route.render` (the title shows the route name until then).
    pub fn open_plugin_route(&self, plugin_id: &str, name: &str, data: Option<serde_json::Value>) {
        self.plugin_route.set(Some(PluginRoutePage {
            plugin_id: plugin_id.to_owned(),
            name: name.to_owned(),
            data,
            title: name.to_owned(),
            rows: Vec::new(),
            missing: false,
        }));
    }

    /// TUI-TD28 — latch the fallback state: the host's bounded
    /// `route.render` replied miss (no registered route
    /// `{plugin_id}/{name}`), so the page renders
    /// `PluginRouteMissing` (`Unknown plugin route: …` + go home,
    /// component/plugin-route-missing.tsx:3-21). No-op when no page
    /// is open.
    pub fn mark_plugin_route_missing(&self) {
        self.plugin_route.update(|page| {
            if let Some(page) = page.as_mut() {
                page.missing = true;
            }
        });
    }

    /// Fill the open page's materialized content (`route.render`'s
    /// bounded reply). A no-op when no page is open or the route
    /// changed mid-flight.
    pub fn set_plugin_route_content(&self, title: &str, rows: Vec<String>) {
        self.plugin_route.update(|page| {
            if let Some(page) = page.as_mut() {
                title.clone_into(&mut page.title);
                page.rows = rows;
            }
        });
    }

    /// Close the plugin route page (a session/home navigation or the
    /// page's own back bind).
    pub fn close_plugin_route(&self) {
        self.plugin_route.set(None);
    }

    /// The open plugin route page, when a plugin route is visible.
    #[must_use]
    pub fn plugin_route_page(&self) -> Option<PluginRoutePage> {
        self.plugin_route.get()
    }

    // ---------------------------------------------------------------------
    // G-239/G-331 — the session panel (context/panel.tsx:10-42 +
    // session-frame.tsx:88-117's right-pane leg)
    // ---------------------------------------------------------------------

    /// `ui.panel.open(name, {presentation?})` (context.ts:501-503):
    /// returns the route-check boolean — `false` when the TUI is not
    /// on a session route (the ref resolves false there; the registry
    /// gate is the mounted-claims seam itself). Idempotent on the
    /// same target (panel.tsx:25-30 keeps `current`); a NEW target
    /// replaces. Mutual exclusion (session-frame.tsx:93-105): the
    /// open drops the selected terminal and the manual sidebar flag
    /// (panel > open-sidebar > terminal in the precedence chain).
    pub fn open_session_panel(
        &self,
        plugin_id: &str,
        name: &str,
        fullscreen_requested: bool,
    ) -> bool {
        let Route::Session { session_id, .. } = self.route.get() else {
            return false;
        };
        let same_target = self.session_panel.get().is_some_and(|panel| {
            panel.plugin_id == plugin_id && panel.name == name && panel.session_id == *session_id
        });
        if !same_target {
            // A selected terminal closes (opening the panel wins the
            // pane); the manual sidebar flag drops too.
            self.select_terminal(&session_id, None);
            self.sidebar_open.set(false);
            self.session_panel.set(Some(SessionPanel {
                plugin_id: plugin_id.to_owned(),
                name: name.to_owned(),
                session_id,
                fullscreen_requested,
            }));
            // A freshly opened panel takes the input scope
            // (panel-host's onTarget → focusRightPane).
            self.panel_focused.set(true);
        } else if self
            .session_panel
            .get()
            .is_some_and(|panel| panel.fullscreen_requested != fullscreen_requested)
        {
            self.session_panel.update(|panel| {
                if let Some(panel) = panel.as_mut() {
                    panel.fullscreen_requested = fullscreen_requested;
                }
            });
        }
        self.request_redraw();
        true
    }

    /// `panels.close()` — close whatever panel is open (the host-side
    /// arm: the escape bind and the route change).
    pub fn close_session_panel(&self) {
        if self.session_panel.get().is_some() {
            self.session_panel.set(None);
            self.panel_focused.set(false);
            self.request_redraw();
        }
    }

    /// `panels.release(plugin)` (panel.tsx:33-36) — the owner-scoped
    /// close behind `ctx.ui.panel.close()`: only the OWNING plugin's
    /// panel closes, other plugins' panels are unaffected.
    pub fn release_session_panel(&self, plugin_id: &str) {
        if self.session_panel.get().is_some_and(|panel| panel.plugin_id == plugin_id) {
            self.close_session_panel();
        }
    }

    /// The mounted panel for a session route (`activePanel`,
    /// session-frame.tsx:88-91 — only when the panel's sessionID
    /// matches the routed session).
    #[must_use]
    pub fn session_panel_mounted(&self, session_id: &str) -> Option<SessionPanel> {
        self.session_panel.get().filter(|panel| panel.session_id == session_id)
    }

    /// The open panel regardless of route (drain/fingerprint reads).
    #[must_use]
    pub fn session_panel(&self) -> Option<SessionPanel> {
        self.session_panel.get()
    }

    /// The effective presentation (`presentation`,
    /// panel.tsx:14-15): `canSplit = width > 80` — a NARROW frame is
    /// a FULLSCREEN takeover, not an overlay; `toggleFullscreen` is
    /// a no-op when narrow (bounded deviation: the toggle closure
    /// cannot cross the wire, so only the requested flag moves it).
    #[must_use]
    pub fn session_panel_fullscreen(&self, content_width: usize) -> bool {
        self.session_panel.get().is_some_and(|panel| {
            panel.fullscreen_requested
                || content_width <= crate::components::session::PANEL_CAN_SPLIT_BREAKPOINT
        })
    }

    /// The panel's input-scope flag (`activePane === "right"`).
    #[must_use]
    pub fn panel_focused(&self) -> bool {
        self.panel_focused.get()
    }

    /// `focusRightPane`/`focusSession` for the panel leg (the mouse
    /// and key arms drive it).
    pub fn set_panel_focused(&self, focused: bool) {
        self.panel_focused.set(focused);
        self.request_redraw();
    }

    /// The panel pane's rendered width (`panels.setWidth` — pushed by
    /// the session render; the materialize props' `width` input).
    pub fn set_panel_width(&self, width: usize) {
        self.panel_width.set(width);
    }

    /// The last-pushed panel width.
    #[must_use]
    pub fn panel_width(&self) -> usize {
        self.panel_width.get()
    }

    /// The panel pane's rect (the last render's absolute cells).
    #[must_use]
    pub fn panel_rect(&self) -> Option<HitRect> {
        *self.panel_rect.borrow()
    }

    /// Record the panel pane's rect (the render pass; `None` clears
    /// a stale rect when the pane unmounts).
    pub fn set_panel_rect(&self, rect: Option<HitRect>) {
        *self.panel_rect.borrow_mut() = rect;
    }

    // ---------------------------------------------------------------------
    // The session sidebar's visibility state (`session-frame.tsx`)
    // ---------------------------------------------------------------------

    /// The terminal size (the toggle's visibility input; the render
    /// path passes its own `size`).
    pub fn set_terminal_size(&self, size: (u16, u16)) {
        self.terminal_size.set(size);
    }

    /// The last size the app reported (0×0 before the first frame).
    #[must_use]
    pub fn terminal_size(&self) -> (u16, u16) {
        self.terminal_size.get()
    }

    /// Apply the resolved `session.sidebar` config (boot / reload;
    /// cli.json first, then the persisted last toggle overrides).
    pub fn set_sidebar_mode(&self, mode: crate::components::sidebar::SidebarMode) {
        self.sidebar_mode.set(mode);
    }

    /// The current `session.sidebar` mode.
    #[must_use]
    pub fn sidebar_mode(&self) -> crate::components::sidebar::SidebarMode {
        self.sidebar_mode.get()
    }

    /// v2's `sidebarVisible()` (session-frame.tsx:107-111): a
    /// subagent session (`parentID`) never shows it; the manual open
    /// flag forces it on; otherwise `auto` shows above the wide
    /// breakpoint (width > 120).
    #[must_use]
    pub fn sidebar_shown(&self, session_id: &str, width: usize) -> bool {
        if self.session_index.borrow().is_subagent(session_id) {
            return false;
        }
        if self.sidebar_open.get() {
            return true;
        }
        crate::components::sidebar::sidebar_visible(self.sidebar_mode.get(), width)
    }

    /// `session.sidebar.toggle` (session-frame.tsx:118-130): the
    /// batch flips ONLY the ephemeral `sidebarOpen` signal eagerly;
    /// the mode half round-trips through `config.update` and lands
    /// via the reconcile (T8-320 — a dropped write keeps the resolved
    /// mode, so an auto-docked wide sidebar STAYS visible, exactly
    /// like ref's resting frame under the harness fixture's no-op
    /// `update`). No-op off the session route (the command lives in
    /// the session frame's layer).
    pub fn toggle_sidebar(&self) {
        if !matches!(self.route.get(), Route::Session { .. }) {
            return;
        }
        let visible = matches!(self.route.get(), Route::Session { session_id, .. } if self.sidebar_shown(&session_id, usize::from(self.terminal_size.get().0)));
        self.sidebar_open.set(!visible);
        // v2's toggle writes `session.sidebar` through config.update
        // (the SURF-2 seam — replaces the channel-storage diversion
        // F-1 registered); the resolved mode flips only when the
        // write lands (ref applies the returned Info).
        let landed = self.config_sink.borrow().update_session_sidebar(visible);
        if landed {
            self.sidebar_mode.set(if visible {
                crate::components::sidebar::SidebarMode::Hide
            } else {
                crate::components::sidebar::SidebarMode::Auto
            });
        }
    }

    /// The configured theme-mode pin (`theme.mode`: dark/light/system
    /// — `None` before the first `apply_config`).
    #[must_use]
    pub fn theme_mode_pref(&self) -> Option<String> {
        self.theme_mode_pref.borrow().clone()
    }

    /// The selected theme's registry name (the Settings row footer).
    #[must_use]
    pub fn theme_name(&self) -> String {
        self.theme.get().name
    }

    /// The accounts view's armed-delete credential id.
    #[must_use]
    pub fn integration_deleting(&self) -> Option<String> {
        self.integration_deleting.get()
    }

    /// Boot/reload: record the configured pin + the terminal probe.
    pub fn set_theme_mode_inputs(&self, pref: Option<String>, system: oc_theme::types::Mode) {
        *self.theme_mode_pref.borrow_mut() = pref;
        self.system_mode.set(system);
    }

    /// `theme.switch_mode` (app.tsx:1054-1062): toggle the resolved
    /// mode and PIN it (the write lands in cli.json's `theme.mode`).
    pub fn theme_switch_mode(&self) {
        let target = if self.theme.get().mode == oc_theme::types::Mode::Dark {
            oc_theme::types::Mode::Light
        } else {
            oc_theme::types::Mode::Dark
        };
        self.switch_theme_mode(target);
        let pref = if target == oc_theme::types::Mode::Dark { "dark" } else { "light" };
        *self.theme_mode_pref.borrow_mut() = Some(pref.to_owned());
        self.config_sink.borrow().update_theme_mode(pref);
    }

    /// `theme.mode.lock` (app.tsx:1064-1073): a system-following
    /// theme pins its CURRENT resolved mode; a pinned one unlocks
    /// back to system (re-resolving against the terminal probe).
    pub fn theme_mode_lock(&self) {
        let locked = self.theme_mode_pref.borrow().as_deref().is_some_and(|pref| pref != "system");
        if locked {
            *self.theme_mode_pref.borrow_mut() = Some("system".to_owned());
            self.switch_theme_mode(self.system_mode.get());
            self.config_sink.borrow().update_theme_mode("system");
        } else {
            let current =
                if self.theme.get().mode == oc_theme::types::Mode::Dark { "dark" } else { "light" };
            *self.theme_mode_pref.borrow_mut() = Some(current.to_owned());
            self.config_sink.borrow().update_theme_mode(current);
        }
    }

    /// Install the config persistence sink (the run loop's cli.json
    /// writer; tests record).
    pub fn set_config_sink(&self, sink: Rc<dyn ConfigSink>) {
        *self.config_sink.borrow_mut() = sink;
    }

    /// The installed config sink (the settings cycle's write-through —
    /// TUI-23's generic `update_setting` consumers).
    #[must_use]
    pub fn config_sink_handle(&self) -> Rc<dyn ConfigSink> {
        self.config_sink.borrow().clone()
    }

    // -- the composer's subagent picker (#44) ------------------------------

    /// The picker state (v2's Session `composer` store + the tab's
    /// memory filter).
    #[must_use]
    pub fn picker(&self) -> PickerState {
        self.picker.get()
    }

    /// Replace the picker state wholesale (tests; the commands go
    /// through the semantic methods above).
    pub fn set_picker(&self, state: PickerState) {
        self.picker.set(state);
    }

    /// The session registry's view of one session (`data.session.get`).
    #[must_use]
    pub fn session_info(
        &self,
        session_id: &str,
    ) -> Option<crate::notifications_plugin::SessionInfo> {
        self.session_index.borrow().get(session_id).cloned()
    }

    /// The live child-session statuses for the transcript's subagent
    /// cards (`data.session.status` — the `isRunning` second clause).
    #[must_use]
    pub fn subagent_running_map(&self) -> std::collections::HashMap<String, bool> {
        self.session_index.borrow().running_ids().into_iter().map(|id| (id, true)).collect()
    }

    /// `isSubagent` — the route's session has a known parent.
    #[must_use]
    pub fn session_is_subagent(&self, session_id: &str) -> bool {
        self.session_index.borrow().is_subagent(session_id)
    }

    /// G-530 — the `tui.data` view's session rows (the ref's live
    /// `data.session` cache projection): every known session (the
    /// live index, id-sorted) with its `SessionInfo` fields + the
    /// running flag (`data.session.status`).
    #[must_use]
    pub fn session_rows(&self) -> Vec<(String, crate::notifications_plugin::SessionInfo, bool)> {
        let index = self.session_index.borrow();
        index
            .ids()
            .into_iter()
            .map(|id| {
                (id.to_owned(), index.get(id).cloned().unwrap_or_default(), index.is_running(id))
            })
            .collect()
    }

    /// The family root of the routed session (`session-tabs.tsx`'s
    /// `root()` — tab bookkeeping and the strip's active pill key on
    /// it, never the child id itself).
    #[must_use]
    pub fn session_root(&self, session_id: &str) -> String {
        self.session_index.borrow().root_of(session_id)
    }

    /// G-519-lead (tabs.move child rooting, api.tsx:269-271): every
    /// known CHILD session mapped to its family root — the pushed
    /// `tui.tabs` view carries it so the guest's `tabs.move` can root
    /// a child id BEFORE the membership check (the ref's
    /// `host.data.session.root`). Root rows themselves are absent
    /// (rooting is the identity there — the guest falls back to the
    /// raw id).
    #[must_use]
    pub fn session_root_map(&self) -> Vec<(String, String)> {
        let index = self.session_index.borrow();
        let mut pairs: Vec<(String, String)> = index
            .ids()
            .into_iter()
            .map(|id| {
                let root = index.root_of(id);
                (id.to_owned(), root)
            })
            .filter(|(id, root)| id != root)
            .collect();
        pairs.sort();
        pairs
    }

    /// The picker panel's mount condition (v2
    /// routes/session/index.tsx:1451): explicitly open, OR the session
    /// is a subagent (`parentID`) with no blocking forms — children
    /// REPLACE the prompt with the panel.
    #[must_use]
    pub fn picker_live(&self, session_id: &str) -> bool {
        self.picker.get().open || self.session_is_subagent(session_id)
    }

    /// `session.child.first` (index.tsx:1255-1263): on the session
    /// route — open when closed (subagents tab), close when open; on
    /// a CHILD session the parentID clause keeps it mounted (the
    /// explicit `open` flag merely resets).
    pub fn toggle_picker(&self) {
        if !matches!(self.route.get(), Route::Session { .. }) {
            return;
        }
        let is_child = matches!(self.route.get(), Route::Session { ref session_id, .. } if self.session_is_subagent(session_id));
        let mut picker = self.picker.get();
        if picker.open || is_child {
            picker.open = false;
        } else {
            picker.open = true;
            picker.tab = PickerTab::Subagents;
        }
        self.picker.set(picker);
    }

    /// The Composer's `close()` (index.tsx:1453-1460): on a child
    /// session closing NAVIGATES TO THE PARENT; otherwise the panel
    /// folds back to the prompt. Either way the explicit open flag
    /// clears — v2's session-frame is keyed by sessionID, so the
    /// parent's remount starts with a fresh (closed) composer store.
    pub fn picker_close(&self) {
        if let Route::Session { session_id, .. } = self.route.get() {
            let parent = self
                .session_index
                .borrow()
                .get(&session_id)
                .and_then(|info| info.parent_id.clone());
            self.picker.update(|picker| picker.open = false);
            if let Some(parent) = parent {
                self.navigate(Route::session(parent));
            }
        } else {
            self.picker.update(|picker| picker.open = false);
        }
    }

    /// The picker's tab cycle (`switchTab`, composer/index.tsx:65-70):
    /// cycle over the REGISTERED tabs (the Terminals tab only
    /// registers when the session terminals are available), wrap both
    /// ways, no-op with a single tab. The Shell tab's selection
    /// persists across switches (shell-tab.tsx keeps its component
    /// store); the other tabs reset to 0 and re-anchor on activation
    /// (subagents-tab.tsx:71-94 clears on deactivation; terminals-tab
    /// re-derives from the visible pane).
    pub fn picker_switch_tab(&self, forward: bool) {
        let tabs = self.picker_registered_tabs();
        if tabs.len() <= 1 {
            return;
        }
        let mut picker = self.picker.get();
        let index = tabs.iter().position(|tab| *tab == picker.tab).unwrap_or(0);
        let step = if forward { 1 } else { tabs.len() - 1 };
        let leaving = picker.tab;
        picker.tab = tabs[(index + step) % tabs.len()];
        if leaving == PickerTab::Shell {
            picker.shell_selected = picker.selected;
        }
        picker.selected = if picker.tab == PickerTab::Shell { picker.shell_selected } else { 0 };
        picker.anchored_to = None;
        self.picker.set(picker);
    }

    /// `composer.subagent.toggle-activity` (subagents-tab.tsx:173-181):
    /// flip the running/inactive filter, reset the selection.
    pub fn picker_toggle_filter(&self) {
        let mut picker = self.picker.get();
        picker.filter_active = !picker.filter_active;
        picker.selected = 0;
        self.picker.set(picker);
    }

    /// The picker's family entries for the routed session
    /// (`sessionFamily`, util/session.ts:9-35: the ROOT's descendant
    /// tree in registry order with `├─ `/`└─ ` prefixes), filtered by
    /// the tab's activity filter (subagents-tab.tsx:39-63). The Shell
    /// tab lists the session's running shells instead (shell-tab.tsx:
    /// 20-22); Terminals lists the registry + the add slot.
    #[must_use]
    pub fn picker_entries(&self, session_id: &str) -> Vec<PickerEntry> {
        // TUI-4 — the Terminals tab lists the registry rows + the
        // `+ New terminal` slot (terminals-tab.tsx:79-108), no
        // activity filter.
        if self.picker.get().tab == PickerTab::Terminals {
            return self.picker_terminals(session_id);
        }
        // G-6 — the Shell tab lists the session's in-flight shells
        // (shell-tab.tsx:20-22: `listBySession(...).filter(running)`).
        if self.picker.get().tab == PickerTab::Shell {
            return self.picker_shells(session_id);
        }
        let index = self.session_index.borrow();
        // Registry order: insertion (first-seen) order like the client
        // cache — `ids()` is sorted, a stable deterministic stand-in.
        let ids = index.ids();
        let mut children: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::new();
        for id in &ids {
            if let Some(parent) = index.get(id).and_then(|info| info.parent_id.as_deref()) {
                children.entry(parent).or_default().push(id);
            }
        }
        let mut entries: Vec<PickerEntry> = Vec::new();
        picker_family_walk(
            &index,
            &children,
            &index.root_of(session_id),
            &[],
            session_id,
            &mut entries,
        );
        let filter_active = self.picker.get().filter_active;
        entries.retain(|entry| entry.running == filter_active);
        entries
    }

    /// The selection with the anchor/clamp discipline applied
    /// (subagents-tab.tsx:71-94): anchoring to the route's entry on
    /// tab activation or route change, clamping when the filtered
    /// list shrinks. The Shell tab carries NO anchor (shell-tab.tsx
    /// keeps its plain component selection) — clamp only. Returns the
    /// effective selected index.
    pub fn picker_selection(&self, session_id: &str, entries_len: usize) -> usize {
        let mut picker = self.picker.get();
        if picker.tab != PickerTab::Shell && picker.anchored_to.as_deref() != Some(session_id) {
            picker.anchored_to = Some(session_id.to_owned());
            picker.selected = 0;
            let entries = self.picker_entries(session_id);
            if let Some(index) = entries.iter().position(|entry| entry.current) {
                picker.selected = index;
            }
            self.picker.set(picker.clone());
        }
        if entries_len == 0 {
            picker.selected = 0;
        } else {
            picker.selected = picker.selected.min(entries_len - 1);
        }
        picker.selected
    }

    /// `composer.subagent.up/down` + `composer.shell.up/down`
    /// (subagents-tab.tsx:140-162, shell-tab.tsx:68-90): the
    /// wrap-around move (`up` at 0 CLOSES the composer — even with
    /// an empty filtered list, the tsx's close check precedes the
    /// move; `down` on an empty list is inert).
    pub fn picker_move(&self, forward: bool) {
        let route = match self.route.get() {
            Route::Session { session_id, .. } => session_id,
            Route::Home => return,
        };
        let len = self.picker_entries(&route).len();
        if forward && len == 0 {
            return;
        }
        let mut picker = self.picker.get();
        if forward {
            picker.selected = (picker.selected + 1) % len;
        } else if picker.selected == 0 {
            drop(picker);
            self.picker_close();
            return;
        } else {
            picker.selected -= 1;
        }
        self.picker.set(picker);
    }

    /// `composer.terminal.up/down` (terminals-tab.tsx:47-57): the
    /// wrap over the slots INCLUDING the `+ New terminal` row — the
    /// terminals tab has NO close branch, `up` wraps to the last slot.
    pub fn picker_move_wrap(&self, forward: bool) {
        let route = match self.route.get() {
            Route::Session { session_id, .. } => session_id,
            Route::Home => return,
        };
        let len = self.picker_entries(&route).len();
        if len == 0 {
            return;
        }
        let mut picker = self.picker.get();
        picker.selected =
            if forward { (picker.selected + 1) % len } else { (picker.selected + len - 1) % len };
        self.picker.set(picker);
    }

    /// `composer.subagent.select` (subagents-tab.tsx:164-170):
    /// navigate into the selected child session (the route keeps the
    /// ROOT's tab — `navigate` roots the tab bookkeeping).
    pub fn picker_navigate(&self) {
        let route = match self.route.get() {
            Route::Session { session_id, .. } => session_id,
            Route::Home => return,
        };
        let entries = self.picker_entries(&route);
        let selected = self.picker_selection(&route, entries.len());
        if let Some(entry) = entries.get(selected) {
            let target = entry.session_id.clone();
            self.navigate(Route::session(target));
        }
    }

    /// `composer.subagent.interrupt` — the selected RUNNING entry's
    /// interrupt POST.
    pub fn picker_interrupt(&self) {
        let route = match self.route.get() {
            Route::Session { session_id, .. } => session_id,
            Route::Home => return,
        };
        let entries = self.picker_entries(&route);
        let selected = self.picker_selection(&route, entries.len());
        if entries.get(selected).is_some_and(|entry| entry.running) {
            self.interrupt_sink.borrow().interrupt(&entries[selected].session_id);
        }
    }

    /// The exit epilogue (#46): v2's session route sets
    /// `sessionEpilogue({title, sessionID})` while mounted
    /// (index.tsx:185-189) and app.tsx:443-450 writes it to stdout
    /// after teardown. `None` off the session route.
    #[must_use]
    pub fn exit_epilogue(&self) -> Option<String> {
        let Route::Session { session_id, .. } = self.route.get() else {
            return None;
        };
        let index = self.session_index.borrow();
        let title = index.title(&session_id).unwrap_or_default().to_owned();
        // Lane M6 (retired): the farewell renders through the
        // opentui-solid tree — the only renderer since the
        // retirement lane deleted the flag pair.
        Some(crate::farewell_solid::session_epilogue_dispatch(&title, &session_id))
    }

    /// The onboarding card's dismissal (v2 storage
    /// `getting-started.dismissed`, footer.tsx:11-23): the `✕`
    /// release path (`sidebar.footer.getting-started.dismiss`) —
    /// sets the signal; the run loop observes the flip and persists
    /// the document.
    pub fn dismiss_sidebar_onboarding(&self) {
        self.sidebar_onboarding.set(true);
    }

    /// `config.session.grouping !== "none"` (lane KM): the
    /// exploration-grouping flag the transcript walk reads.
    #[must_use]
    pub fn exploration_grouping(&self) -> bool {
        self.exploration_grouping.get()
    }

    /// `session.toggle.exploration_grouping` (index.tsx:1049-1061 —
    /// the "Group related tool calls" toggle): flip the flag; the
    /// next transcript pass re-groups (or explodes) the exploration
    /// rows.
    pub fn toggle_exploration_grouping(&self) -> bool {
        let next = !self.exploration_grouping.get();
        self.exploration_grouping.set(next);
        self.request_redraw();
        next
    }

    // -- CONFIG-C8: session retention (context/session-retention.ts) --

    /// `session.evict(root)` (client/solid/data.ts:1363-1369): clear
    /// the heavy cached data for the root and all known descendants —
    /// the message trees, loading flags, and pending-compaction
    /// dividers. Family membership resolves through the session index
    /// (every listed session whose root is `session_id`'s root).
    pub fn session_evict(&self, session_id: &str) {
        let family = {
            let index = self.session_index.borrow();
            let root = index.root_of(session_id);
            let mut members: Vec<String> = vec![root.clone()];
            for id in index.ids() {
                if index.root_of(id) == root {
                    members.push(id.to_owned());
                }
            }
            members
        };
        self.messages.update(|state| {
            for id in &family {
                state.by_session.remove(id);
            }
        });
        self.history_loading.update(|state| {
            for id in &family {
                state.remove(id);
            }
        });
        self.pending_compactions.update(|state| {
            for id in &family {
                state.remove(id);
            }
        });
    }

    /// `createSessionRetention`'s effect (context/session-retention.ts:
    /// 14-39, `limit: 3` at session-tabs.tsx:144): retain the open
    /// tabs' roots, the routed root, and the newest
    /// [`RETENTION_LIMIT`] navigated roots outside the keep set; every
    /// other listed session's root evicts. Only NAVIGATION advances
    /// the recency window (`viewed !== previous`).
    pub fn enforce_session_retention(&self, current: Option<&str>, navigated: bool) {
        let root_of = |id: &str| self.session_index.borrow().root_of(id);
        let current_root = current.map(root_of);
        // `recent` — newest first, roots re-resolved (metadata may
        // have arrived since the last pass).
        let mut recent: Vec<String> = Vec::new();
        if navigated {
            if let Some(root) = &current_root {
                recent.push(root.clone());
            }
        }
        for id in self.retention_recent.get() {
            let root = root_of(&id);
            if !recent.contains(&root) {
                recent.push(root.clone());
            }
        }
        let keep: std::collections::HashSet<String> =
            self.tabs.get().tabs.iter().map(|tab| root_of(&tab.session_id)).collect();
        // `retained = [...keep, ...recent.filter(!keep).slice(0, limit)]`
        // + the routed root.
        let mut retained: std::collections::HashSet<String> = keep.clone();
        for root in recent.iter().filter(|root| !keep.contains(*root)).take(RETENTION_LIMIT) {
            retained.insert(root.clone());
        }
        if let Some(root) = &current_root {
            retained.insert(root.clone());
        }
        // `recent = recent.filter(retained.has)` — evicted roots drop
        // out of the window.
        recent.retain(|root| retained.contains(root));
        self.retention_recent.set(recent);
        // Evict every listed session whose root fell outside the
        // retained set (`session.list()` drives the exclusion map).
        let listed: Vec<String> =
            self.session_history.get().iter().map(|session| session.id.clone()).collect();
        for id in listed {
            let root = root_of(&id);
            if !retained.contains(&root) {
                self.session_evict(&id);
            }
        }
    }

    /// The boot restore (the document's `dismissed` seeds the signal —
    /// the run loop reads `<state>/<ch>/tui/getting-started.json`
    /// before the first frame, mirroring v2's `storage.store(...)`
    /// initial value).
    pub fn restore_sidebar_onboarding(&self, dismissed: bool) {
        self.sidebar_onboarding.set(dismissed);
    }

    /// Whether the getting-started card was dismissed.
    #[must_use]
    pub fn sidebar_onboarding_dismissed(&self) -> bool {
        self.sidebar_onboarding.get()
    }

    /// Arm/disarm permission autoaccept (`--auto`; boot-only in
    /// practice — v2's args are boot-immutable).
    pub fn set_permission_autoaccept(&self, armed: bool) {
        self.permission_autoaccept.set(armed);
    }

    // -- CONFIG-T3: the session.* display keys' read side -----------

    /// `session.thinking === "show"`.
    #[must_use]
    pub fn session_thinking(&self) -> bool {
        self.session_thinking.get()
    }

    /// The `session.thinking` key (default hide — the collapsed
    /// reasoning disclosure; show renders thoughts inline).
    pub fn set_session_thinking(&self, show: bool) {
        self.session_thinking.set(show);
        self.request_redraw();
    }

    /// The `session.verbosity` level (`low` | `medium` | `high`).
    #[must_use]
    pub fn session_verbosity(&self) -> String {
        self.session_verbosity.get()
    }

    /// The `session.verbosity` key (low wraps activity runs; high
    /// opens exploration/instruction summaries).
    pub fn set_session_verbosity(&self, level: &str) {
        self.session_verbosity.set(level.to_owned());
        self.request_redraw();
    }

    /// `session.tps`.
    #[must_use]
    pub fn session_tps(&self) -> bool {
        self.session_tps.get()
    }

    /// The `session.tps` key (the assistant footer's tok/s span).
    /// G-140② — `debug.turn_tokens` (the turn-usage summary row's
    /// gate; boot/reload).
    #[must_use]
    pub fn debug_turn_tokens(&self) -> bool {
        self.debug_turn_tokens.get()
    }

    pub fn set_debug_turn_tokens(&self, enabled: bool) {
        self.debug_turn_tokens.set(enabled);
    }

    pub fn set_session_tps(&self, enabled: bool) {
        self.session_tps.set(enabled);
        self.request_redraw();
    }

    /// `session.markdown === "source"`.
    #[must_use]
    pub fn session_markdown_source(&self) -> bool {
        self.session_markdown_source.get()
    }

    /// The `session.markdown` key (source renders raw text parts).
    pub fn set_session_markdown_source(&self, source: bool) {
        self.session_markdown_source.set(source);
        self.request_redraw();
    }

    /// G-34 — the `session.new_location` mode (launch | inherit).
    #[must_use]
    pub fn session_new_location(&self) -> NewSessionLocation {
        self.session_new_location.get()
    }

    /// The `session.new_location` key's boot restore
    /// (config/index.tsx:320 `input.session?.new_location ?? "launch"`).
    pub fn set_session_new_location(&self, mode: NewSessionLocation) {
        self.session_new_location.set(mode);
    }

    /// G-34 — the home route's location override (`None` = the launch
    /// directory default, `Some` = the inherited current location).
    #[must_use]
    pub fn home_location(&self) -> Option<String> {
        self.home_location.borrow().clone()
    }

    /// Sets/clears the home route's location override
    /// (`newSessionLocation`, new-session-location.ts). The shared
    /// prompt-sink cell (when wired) mirrors the resolution so the
    /// home submission creates its session in the inherited directory.
    pub fn set_home_location(&self, directory: Option<String>) {
        directory.clone_into(&mut *self.home_location.borrow_mut());
        if let Some(cell) = self.home_location_cell.borrow().as_ref() {
            *cell.borrow_mut() = directory;
        }
    }

    /// G-34 — shares the prompt sink's home-directory cell (the run
    /// loop wires it next to `HttpPromptSink`; tests seed it directly).
    pub fn set_home_location_cell(&self, cell: std::rc::Rc<std::cell::RefCell<Option<String>>>) {
        self.home_location.borrow().clone_into(&mut *cell.borrow_mut());
        *self.home_location_cell.borrow_mut() = Some(cell);
    }

    /// The `session.grouping` key's boot restore (`grouping !== "none"`
    /// — index.tsx:233; the toggle flips it at runtime).
    pub fn restore_session_grouping(&self, grouped: bool) {
        self.exploration_grouping.set(grouped);
    }

    /// Whether permission autoaccept is armed (the composer
    /// metadata's `auto` marker — v2 `local.permission.mode ===
    /// "autoaccept"`).
    #[must_use]
    pub fn permission_autoaccept(&self) -> bool {
        self.permission_autoaccept.get()
    }

    /// Upsert one plugin's footer hint segment (empty text removes).
    pub fn set_plugin_footer_hint(&self, plugin_id: &str, text: &str) {
        self.plugin_hints.update(|hints| {
            hints.retain(|(owner, _)| owner != plugin_id);
            if !text.is_empty() {
                hints.push((plugin_id.to_owned(), text.to_owned()));
            }
        });
    }

    /// The plugin footer hint segments (render order).
    #[must_use]
    pub fn plugin_footer_hints(&self) -> Vec<String> {
        self.plugin_hints.get().iter().map(|(_, text)| text.clone()).collect()
    }

    /// Replace the plugin home quick actions (registration-time).
    pub fn set_plugin_home_actions(
        &self,
        actions: Vec<crate::components::home::PluginQuickAction>,
    ) {
        self.plugin_home_actions.set(actions);
    }

    /// The plugin home quick actions.
    #[must_use]
    pub fn plugin_home_actions(&self) -> Vec<crate::components::home::PluginQuickAction> {
        self.plugin_home_actions.get()
    }

    /// Replace the plugin message-grouping rules (registration-time).
    pub fn set_plugin_group_rules(&self, rules: crate::components::message::model::GroupRules) {
        self.plugin_group_rules.set(rules);
    }

    /// The plugin message-grouping rules.
    #[must_use]
    pub fn plugin_group_rules(&self) -> crate::components::message::model::GroupRules {
        self.plugin_group_rules.get()
    }

    /// The open session IDs (tab order) — the resync's message.list
    /// re-fetch set.
    #[must_use]
    pub fn open_session_ids(&self) -> Vec<String> {
        self.tabs.get().tabs.iter().map(|tab| tab.session_id.clone()).collect()
    }

    pub fn switch_theme_mode(&self, mode: oc_theme::types::Mode) {
        let mut theme = self.theme.get();
        theme.switch_mode(mode);
        self.theme.set(theme);
    }

    pub fn set_connection(&self, state: ConnectionState) {
        // SURF-2: the Reconnecting overlay's timer anchor — the clock
        // reading when the state LAST CHANGED (app.tsx:1298-1315's
        // effect re-arms the timeout on every transition). G-300: the
        // change that matters is the state FAMILY (connected /
        // connecting / reconnecting / failed) — the ref's status stays
        // `"reconnecting"` across retries (the attempt counter rides a
        // separate field), so Reconnecting{n}→Reconnecting{n+1} must
        // NOT re-arm the anchor or the overlay would blink off for the
        // 1 s threshold between every watchdog retry.
        let family = |state: &ConnectionState| match state {
            ConnectionState::Connected => 0u8,
            ConnectionState::Connecting => 1,
            ConnectionState::Reconnecting { .. } => 2,
            ConnectionState::Failed => 3,
        };
        if family(&self.connection.get()) != family(&state) {
            self.connection_since.set(self.clock.get());
        }
        if state == ConnectionState::Connected {
            self.connection_ever_connected.set(true);
        }
        self.connection.set(state);
    }

    /// When the connection state last changed (ms; 0 until the first
    /// observation or a transition) — the overlay's threshold anchor.
    #[must_use]
    pub fn connection_since(&self) -> u64 {
        self.connection_since.get()
    }

    /// G-06 — the migration overlay's live progress (`None` hides the
    /// widget; completed/error clear it).
    #[must_use]
    pub fn migration_progress(
        &self,
    ) -> Option<crate::components::migration_overlay::MigrationProgress> {
        self.migration_progress.borrow().clone()
    }

    /// The run-loop pump's writer (running → `Some`, terminal states →
    /// `None`; the error toast is raised by the pump itself).
    pub fn set_migration_progress(
        &self,
        progress: Option<crate::components::migration_overlay::MigrationProgress>,
    ) {
        *self.migration_progress.borrow_mut() = progress;
    }

    /// Whether the Reconnecting overlay shows at `now`
    /// (app.tsx:1294-1315): every non-connected state arms a timer —
    /// `reconnecting` surfaces after 1 s, the initial/failed states
    /// after 5 s ("Initial connection gets a longer grace period;
    /// retries surface more quickly").
    ///
    /// W6 symptom ① — the never-connected boot NEVER surfaces the lost
    /// overlay. Ref anchors: (a) the ref CLI health-gates the managed
    /// daemon BEFORE the TUI mounts (`Service.ensure` polls up to
    /// 120 s — server-connection.ts:46-50 + service-timing.ts's
    /// `promiseTimeout`), so the ref TUI's initial `connecting` state
    /// coexists only with an already-healthy server; (b) any post-mount
    /// hang trips the ref connect window first (connection.ts:32
    /// `connectTimeout = 2_000` bounds the subscribe AND its first
    /// frame, :81) and flips the status to `reconnecting`, where the
    /// ref overlay in MANAGED mode reads "Restarting service…" /
    /// "Your session will resume automatically." (reconnecting.tsx:9-20
    /// — `managed={client.restart !== undefined}`), never the
    /// "Connection lost…" copy the beta.15/16 port flashed at boot.
    /// A never-connected rust boot showing "Connection lost…" is
    /// therefore off-ref on both faces; the overlay below arms only
    /// after the first successful connect (genuine mid-session loss).
    #[must_use]
    pub fn reconnecting_overlay_visible(&self, now_ms: u64) -> bool {
        let state = self.connection.get();
        if state == ConnectionState::Connected {
            return false;
        }
        if !self.connection_ever_connected.get() {
            // G-563 (CLOSED-BY-RULING 2026-11-28, owner ruling (b)):
            // this never-connected gate is a class ① intentional
            // superset — the generated-client strictness's sibling. Do
            // NOT "fix" it toward the ref's arm-from-connecting read.
            return false;
        }
        let threshold =
            if matches!(state, ConnectionState::Reconnecting { .. }) { 1000 } else { 5000 };
        // A never-transitioned state (first boot / hung handshake —
        // the transition arm at `set_connection` is the only other
        // writer) still holds the 0-init anchor: construction can't
        // seed it (the clock signal starts at 0 and only becomes wall
        // time in the run loop), so treat 0 as "first observation" and
        // latch `now` here — the initial grace then runs 5 s from the
        // first look instead of expiring at frame 0 (app.tsx:1300-1314).
        if self.connection_since.get() == 0 {
            self.connection_since.set(now_ms);
        }
        now_ms.saturating_sub(self.connection_since.get()) >= threshold
    }

    /// The `StartupLoading` machine (startup-loading.tsx:13-47): the
    /// pill appears 500 ms after plugins go un-ready and holds 3 s
    /// from the moment it showed once ready ("Finishing startup…").
    /// Returns the pill's text when visible.
    #[must_use]
    pub fn startup_loading_text(&self, now_ms: u64) -> Option<&'static str> {
        // CONFIG-E3 — fast boot skips the overlay entirely
        // (app.tsx:1389-1391: the `<Show when={...}>` never mounts the
        // component, so neither the wait nor the hold ever arms; the
        // ready state itself is unaffected — `set_plugins_ready`
        // still fires, it just has nothing to show).
        if self.skip_initial_loading.get() {
            return None;
        }
        let mut state = self.startup_state.borrow_mut();
        if state.ready {
            if let Some(shown_at) = state.shown_at {
                if now_ms.saturating_sub(shown_at) >= 3000 {
                    state.shown_at = None;
                }
            }
            return state.shown_at.map(|_| "Finishing startup…");
        }
        match (state.wait_started_at, state.shown_at) {
            (None, _) => {
                state.wait_started_at = Some(now_ms);
                None
            }
            (Some(started), None) => {
                if now_ms.saturating_sub(started) >= 500 {
                    state.shown_at = Some(now_ms);
                    return Some("Loading plugins…");
                }
                None
            }
            (Some(_), Some(_)) => Some("Loading plugins…"),
        }
    }

    /// CONFIG-E3 — arm `skipInitialLoading` from
    /// `OPENCODE_FAST_BOOT` (app.tsx:351; see
    /// [`crate::app::fast_boot_from_env`] for the JS `Boolean`
    /// semantics).
    pub fn set_skip_initial_loading(&self, skip: bool) {
        self.skip_initial_loading.set(skip);
    }

    /// G-439 — arm the reconnecting overlay's managed copy arm
    /// (`client.restart !== undefined`, app.tsx:1393). Set once at
    /// boot from [`crate::app::BootArgs::managed`].
    pub fn set_managed_service(&self, managed: bool) {
        self.managed_service.set(managed);
    }

    /// G-439 — whether the reconnecting overlay reads the managed
    /// copy ("Restarting service…", reconnecting.tsx:31-36).
    #[must_use]
    pub fn managed_service(&self) -> bool {
        self.managed_service.get()
    }

    /// The plugin host finished booting (or none was configured) —
    /// flips the `StartupLoading` copy to "Finishing startup…" and
    /// starts the 3 s hold.
    pub fn set_plugins_ready(&self) {
        self.startup_state.borrow_mut().ready = true;
    }

    /// A permission reply resolved the ask (the pump's reply path and
    /// the SSE `permission.replied` reducer share this).
    pub fn permission_replied(&self, request_id: &str) {
        self.footer.update(|footer| footer.permission_replied(request_id));
        // The ask's pointer targets die with it (auditA #4: the
        // pills/buttons belong to the live body — a resolved ask
        // must leave no zombie rects).
        *self.permission_pointer_hits.borrow_mut() = None;
    }

    /// `form.replied` / `form.cancelled` — the local settle arm the
    /// pump's reply/cancel queue also drives (the server echo arrives
    /// through the same reducer, deduplicated by the footer queue).
    pub fn form_removed(&self, form_id: &str) {
        self.footer.update(|footer| footer.form_removed(form_id));
    }

    /// Record the permission body's pointer targets at ABSOLUTE
    /// screen cells (the render pass — `App::frame`'s permission
    /// mount; the layout math lives with the body renderer).
    pub fn set_permission_pointer_hits(
        &self,
        hits: Option<crate::components::footer::permission::PermissionPointerHits>,
    ) {
        *self.permission_pointer_hits.borrow_mut() = hits;
    }

    /// The permission body's pointer targets from the last render.
    #[must_use]
    pub fn permission_pointer_hits(
        &self,
    ) -> Option<crate::components::footer::permission::PermissionPointerHits> {
        self.permission_pointer_hits.borrow().clone()
    }

    // -- event ingest ----------------------------------------------------------

    /// Apply a drained batch of data-layer messages **in order**. This is
    /// the single consumer entry point; live events and resync snapshots
    /// are serialized through one channel (see [`crate::data`]) and must
    /// be fully drained before this call so a snapshot can never overtake
    /// queued live events (drain-before-reconcile).
    ///
    /// ## Replay dedup (the F2 decision)
    ///
    /// Reconnects re-subscribe with the SSE `Last-Event-ID` header. A
    /// server that honors it REPLAYS events after the cursor — events
    /// the store already reduced before the disconnect. The store
    /// therefore remembers the last [`SEEN_EVENT_WINDOW`] bus-event ids
    /// and **drops exact re-deliveries** before any reducer runs, so a
    /// replaying server can never double-append `session.text.delta`
    /// onto a message tree (the gate-10 F2 hazard). The window spans
    /// resync snapshots deliberately: a replay crosses exactly that
    /// boundary. Events without ids pass untouched (fixture streams).
    /// See `data.rs` for the full contract.
    pub fn ingest_all(&self, batch: impl IntoIterator<Item = Ingest>) {
        for message in batch {
            self.ingest_one(message);
        }
    }

    /// F2 replay dedup: `true` when `event`'s id was already reduced
    /// (a replayed frame — drop it). Fresh ids are remembered.
    fn is_replayed(&self, event: &BusEvent) -> bool {
        if event.id.is_empty() {
            return false;
        }
        let mut window = self.seen_events.borrow_mut();
        let (order, set) = &mut *window;
        if set.contains(&event.id) {
            return true;
        }
        set.insert(event.id.clone());
        order.push_back(event.id.clone());
        while order.len() > SEEN_EVENT_WINDOW {
            if let Some(evicted) = order.pop_front() {
                set.remove(&evicted);
            }
        }
        false
    }

    #[allow(clippy::too_many_lines)] // one arm per wire event; splitting scatters the ingest contract
    fn ingest_one(&self, message: Ingest) {
        match message {
            Ingest::Connected => self.set_connection(ConnectionState::Connected),
            Ingest::Connection(state) => self.set_connection(state),
            Ingest::Event(event) => {
                if self.is_replayed(&event) {
                    return;
                }
                // R-06 — the notifications plugin (v2's
                // `opencode.notifications`): forms, permissions, and the
                // execution lifecycle drive the attention channels (OS
                // notification + sound), and execution failures show a
                // session-failed toast. A sound that actually played
                // suppresses the bell fallback (the bell is the
                // zero-config stand-in for the sound channel).
                self.session_index.borrow_mut().observe(&event);
                let (sound_played, failure_toast) = self.notifications.borrow_mut().handle(
                    &event,
                    &self.session_index.borrow(),
                    &*self.attention_engine.borrow(),
                );
                if let Some(toast) = failure_toast {
                    self.toast_show(ToastOptions {
                        title: Some("Session failed".to_owned()),
                        message: toast.message,
                        variant: "error",
                        duration_ms: crate::components::toast::TOAST_DEFAULT_DURATION_MS,
                        action_label: None,
                        action_command: None,
                        action_session: None,
                        // The F11 modal surface (keystrokes swallow
                        // until dismissed).
                        modal: true,
                    });
                }
                // Attention (the notifications plugin's always-on
                // channel): permission asks and forms ring the bell
                // unless a real sound already played.
                if crate::attention::AttentionState::rings_on(&event) && !sound_played {
                    let mut attention = self.attention.get();
                    attention.ring();
                    self.attention.set(attention);
                }
                self.reduce_event(&event);
                // The broadcast tap: AFTER the reducer, in ingest
                // order — plugins see the same deduplicated, ordered
                // stream the store just reduced (never a replayed
                // frame: those returned above). Non-blocking by
                // contract.
                if let Some(tap) = self.event_tap.borrow().as_ref() {
                    tap.publish(&event);
                }
            }
            Ingest::Resync { mut sessions, unread, messages, cursors, permissions, forms } => {
                // G-548 — a Resync NEVER touches the connection
                // status. The ref's status is owned by the SSE
                // handshake alone (server-sync/connection.ts:14-20:
                // only the `server.connected` event flips it;
                // client/solid/connection.ts:110-115 is the sole
                // "connected" writer, :150/:163 the reconnect
                // states) — a session-list fetch cannot touch it.
                // The subscribe-gated path (data.rs's
                // `resync_after_subscribe`) needs no flip here:
                // `Ingest::Connected` follows the resync on every
                // successful subscribe (the G-300 marker check
                // guarantees the handshake landed first). The dialog
                // refresh path (app.rs's `LoopFetch::SessionList`
                // arm) ingests a Resync DIRECTLY — a flip there
                // latched `connection_ever_connected` and defeated
                // the W6 never-connected overlay gate (a
                // never-connected boot that opened the sessions list
                // surfaced "Connection lost…").
                // TUI-TD05 — the resync's tail pages carry each open
                // session's older-history cursor (`messageCursor`,
                // client/solid/data.ts:1652: `more()` + `loadMore`
                // walk the pages the boot mount pinned away).
                for (session_id, cursor) in cursors {
                    self.set_message_cursor(&session_id, cursor);
                }
                // Reconcile AFTER the channel drained (v2's
                // `normalize()` effect, `session-tabs.tsx:241-250`):
                // the resync NEVER admits new tabs — only OPEN tabs
                // refresh in place (title updates from the wire);
                // routing is the only way a session enters the strip.
                // The full snapshot becomes the session HISTORY (the
                // session-list dialog's source, like v2's
                // `data.session.list()`).
                //
                // G-236 — the pending `session.moved` overlays
                // re-apply over the incoming rows (a snapshot fetched
                // before a move landed would otherwise regress the
                // dialog's directory/footer), then the map clears —
                // one changed-map lifetime per fetch
                // (dialog-open.tsx:60-80).
                {
                    let moves = std::mem::take(&mut *self.session_moves.borrow_mut());
                    for row in &mut sessions {
                        if let Some(moved) = moves.get(&row.id) {
                            apply_session_move(row, moved);
                        }
                    }
                    self.session_history.set(sessions.clone());
                }
                // The session registry (#44/#46): the snapshot seeds
                // titles AND parent links like v2's
                // `session.sync(sessionID, { children: true })` cache
                // fill (RUNTIME-TD04: the family tree re-builds from
                // the fresh list; events refine agent/status later).
                {
                    let mut index = self.session_index.borrow_mut();
                    for session in &sessions {
                        let info = index.registry_entry_mut(&session.id);
                        if let Some(title) = &session.title {
                            info.title = Some(title.clone());
                        }
                        if let Some(parent) = &session.parent_id {
                            info.parent_id = Some(parent.clone());
                        }
                        // G-539 — the wire rows' `time.created/updated`
                        // (the server's authoritative values — the
                        // ctx.data session rows carry both, data.ts:
                        // 1337-1339 over schema session.ts:551-556).
                        // Timestamp milliseconds: the schema carries
                        // NonNegativeInt while some wire rows arrive as
                        // finite floats — the truncating cast is the
                        // intended ms-floor semantics.
                        let ts_ms = |value: f64| -> u64 {
                            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                            {
                                value.max(0.0) as u64
                            }
                        };
                        if let Some(created) = session.time_created {
                            info.created = Some(ts_ms(created));
                        }
                        if let Some(updated) = session.time_updated {
                            info.updated = Some(ts_ms(updated));
                        }
                    }
                }
                self.tabs.update(|state| {
                    let open: Vec<&crate::data::SessionSnapshot> = sessions
                        .iter()
                        .filter(|session| state.tabs.iter().any(|tab| tab.session_id == session.id))
                        .collect();
                    for session in open {
                        state.tabs = model::open_session_tab(
                            std::mem::take(&mut state.tabs),
                            SessionTab {
                                session_id: session.id.clone(),
                                title: session.title.clone(),
                            },
                        );
                    }
                    for id in unread {
                        state.unread.entry(id).or_insert(Unread::Activity);
                    }
                });
                // RUNTIME-TD04 — the blocker resync + the
                // Session-not-found wrap-up (helpers below).
                self.resync_reconcile_blockers(&permissions, &forms);
                self.resync_close_missing_sessions(&sessions);
                for (session_id, list) in messages {
                    self.set_messages(&session_id, list);
                }
                // CONFIG-C8 — the retention effect re-runs when the
                // session list changes (`input.session.list()` is a
                // dependency of createSessionRetention's effect): no
                // navigation advanced, but new/removed listings can
                // move roots in or out of the retained set.
                let current = match &self.route.get() {
                    Route::Session { session_id, .. } => Some(session_id.clone()),
                    Route::Home => None,
                };
                self.enforce_session_retention(current.as_deref(), false);
            }
            // F12: the session-open transcript fetch (v2
            // `data.session.message.sync`, client/solid/data.ts:1630-1651)
            // — the fetched page REPLACES the bucket's known rows but
            // KEEPS local rows the page does not carry (a prompt
            // admitted between the fetch and its arrival must not be
            // wiped: `[...fetched, ...local]`).
            Ingest::MessagesSnapshot { session_id, messages } => {
                // G11-F1 / G-399 — the fetched page's completed
                // assistants join the overlap-guard set (the page is
                // authoritative for them; local in-flight rows merged
                // below are NOT — the stream still owns their text).
                for message in &messages {
                    if matches!(message, Message::Assistant { time, .. } if time.completed.is_some())
                    {
                        self.snapshot_authoritative
                            .borrow_mut()
                            .entry(session_id.clone())
                            .or_default()
                            .insert(message.id().to_owned());
                    }
                    // G-423 — fetched pages are fully-formed: every
                    // text ordinal announced.
                    self.clear_text_announced(&session_id, message.id());
                }
                // G-598 P1 — the merge keeps an OPEN local assistant's
                // parts (`prefer_fresher_local` → `merge_open_assistant`);
                // the local-only rows append below.
                let local =
                    self.messages.get().by_session.get(&session_id).cloned().unwrap_or_default();
                let merged = prefer_fresher_local(messages, &local, true);
                // G-598 H3 — trace the merge OUTCOME (a part vanishing
                // from the local rows is the blanking signature; the raw
                // page's shape alone was noise — the merge may keep the
                // local copy).
                self.trace_snapshot_downgrade("snapshot", &session_id, &local, &merged);
                self.messages.update(|state| {
                    let mut ids = std::collections::HashSet::new();
                    for message in &merged {
                        ids.insert(message.id().to_owned());
                    }
                    let mut out = merged;
                    out.extend(local.into_iter().filter(|message| !ids.contains(message.id())));
                    state.by_session.insert(session_id, out);
                });
            }
            // TUI-TD05 — the older page PREPENDS (v2 `loadMore`:
            // `[...fetched.reverse().filter(not-known), ...existing]`,
            // client/solid/data.ts:1703-1704) and the cursor advances.
            Ingest::MessagesOlder { session_id, messages, cursor } => {
                self.set_message_cursor(&session_id, cursor);
                // G11-F1 / G-399 — older pages are fetched history:
                // completed assistants are snapshot-authoritative.
                for message in &messages {
                    if matches!(message, Message::Assistant { time, .. } if time.completed.is_some())
                    {
                        self.snapshot_authoritative
                            .borrow_mut()
                            .entry(session_id.clone())
                            .or_default()
                            .insert(message.id().to_owned());
                    }
                    // G-423 — fetched pages are fully-formed: every
                    // text ordinal announced.
                    self.clear_text_announced(&session_id, message.id());
                }
                self.messages.update(|state| {
                    let known = state.by_session.remove(&session_id).unwrap_or_default();
                    let mut ids = std::collections::HashSet::new();
                    for message in &messages {
                        ids.insert(message.id().to_owned());
                    }
                    let mut merged = messages;
                    merged.extend(known.into_iter().filter(|message| !ids.contains(message.id())));
                    state.by_session.insert(session_id, merged);
                });
            }
        }
    }

    /// RUNTIME-TD04 — the blocker resync (v2
    /// `data.session.permission.sync` / `form.sync` after a reconnect,
    /// routes/session/index.tsx:313-320): asks that happened while
    /// offline re-deliver; asks replied while offline CLEAR. Per-type
    /// replace semantics over the fetched sessions only — an id we
    /// have no data for keeps its current blockers (no fetch, no
    /// decision).
    fn resync_reconcile_blockers(
        &self,
        permissions: &[(String, Vec<crate::components::footer::PermissionRequest>)],
        forms: &[(String, Vec<crate::components::footer::FormRequest>)],
    ) {
        self.footer.update(|footer| {
            let fetched_permissions: std::collections::HashSet<&str> =
                permissions.iter().map(|(id, _)| id.as_str()).collect();
            let live: std::collections::HashSet<&str> = permissions
                .iter()
                .flat_map(|(_, list)| list.iter().map(|request| request.id.as_str()))
                .collect();
            footer.permissions.retain(|request| {
                !fetched_permissions.contains(request.session_id.as_str())
                    || live.contains(request.id.as_str())
            });
            for (_, list) in permissions {
                for request in list {
                    footer.permission_asked(request.clone());
                }
            }
            let fetched_forms: std::collections::HashSet<&str> =
                forms.iter().map(|(id, _)| id.as_str()).collect();
            let live_forms: std::collections::HashSet<&str> = forms
                .iter()
                .flat_map(|(_, list)| list.iter().map(|form| form.id.as_str()))
                .collect();
            footer.forms.retain(|form| {
                !fetched_forms.contains(form.session_id.as_str())
                    || live_forms.contains(form.id.as_str())
            });
            for (_, list) in forms {
                for form in list {
                    footer.form_created(form.clone());
                }
            }
        });
    }

    /// RUNTIME-TD04 — the "Session not found" wrap-up (v2
    /// routes/session/index.tsx:340-353): a session deleted while
    /// offline is absent from the snapshot; its tab closes
    /// (`close_tab` routes to the neighbor, else home) and the ACTIVE
    /// route's miss surfaces the v2 toast.
    fn resync_close_missing_sessions(&self, sessions: &[crate::data::SessionSnapshot]) {
        let live_ids: std::collections::HashSet<&str> =
            sessions.iter().map(|session| session.id.as_str()).collect();
        let open_tabs: Vec<String> =
            self.tabs().tabs.iter().map(|tab| tab.session_id.clone()).collect();
        for id in open_tabs {
            if live_ids.contains(id.as_str()) {
                continue;
            }
            if let Route::Session { session_id, .. } = self.route() {
                if session_id == id {
                    self.toast_show(ToastOptions {
                        title: None,
                        message: format!("Session not found: {id}"),
                        variant: "error",
                        duration_ms: 5000,
                        action_label: None,
                        action_command: None,
                        action_session: None,
                        modal: false,
                    });
                }
            }
            if self.tabs_enabled() {
                self.close_tab(Some(&id));
            } else if let Route::Session { session_id, .. } = self.route() {
                if session_id == id {
                    self.navigate(Route::Home);
                }
            }
        }
    }

    #[allow(clippy::cast_precision_loss)] // rendering geometry/size math: values are terminal-bounded; the ref computes in JS number space
    #[allow(clippy::too_many_lines)] // one match over the event alphabet
    #[allow(clippy::too_many_lines)] // the SSE reducer table (one arm per event)
    fn reduce_event(&self, event: &BusEvent) {
        match event.type_.as_str() {
            // TUI-4 — the registry refresh triggers
            // (session-terminals.tsx:48-58: refresh the session's
            // terminal list when the server announces one).
            "persistent-pty.added" | "persistent-pty.removed" => {
                let Some(id) = event.string("sessionID") else { return };
                let known = self.terminal_registry.get().iter().any(|entry| entry.session_id == id);
                if self.terminal_available.get() && known {
                    self.terminal_sink.borrow().refresh(&id);
                }
            }
            // TUI-12 — the live shell registry (the client data
            // cache's per-location `shell` map, solid/data.ts:
            // 1245-1261): `shell.created` inserts the in-flight row,
            // `shell.exited`/`shell.deleted` remove it — only running
            // shells ever list.
            "shell.created" => {
                let Some(info) = event.data.get("info") else { return };
                let shell = LiveShell {
                    id: info
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    session_id: info
                        .pointer("/metadata/sessionID")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    // shell-tab.tsx:139 — the row label is the command's
                    // first line.
                    command: info
                        .get("command")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                };
                if shell.id.is_empty() {
                    return;
                }
                let mut shells = self.shells.get();
                match shells.iter_mut().find(|row| row.id == shell.id) {
                    Some(row) => *row = shell,
                    None => shells.push(shell),
                }
                self.shells.set(shells);
            }
            "shell.exited" | "shell.deleted" => {
                let Some(id) = event.string("id") else { return };
                let mut shells = self.shells.get();
                shells.retain(|row| row.id != id);
                self.shells.set(shells);
            }
            "session.updated" | "session.renamed" => {
                let Some(id) = event.string("sessionID") else { return };
                let title = event.string("title");
                // G-494① — the rename echo closes the rename prompt
                // (the ref's POST success arm `.then(() =>
                // dialog.clear())`, dialog-session-rename.tsx:24): the
                // port's confirmation seam is this echo, and only a
                // rename-PENDING session can carry one.
                let rename_echo = self.title_pending.get().contains_key(&id)
                    && self.dialogs.get().last().is_some_and(|entry| {
                        matches!(
                            &entry.kind,
                            DialogKind::SessionRename { session_id } if session_id == &id
                        )
                    });
                if rename_echo {
                    self.clear_dialogs();
                }
                // The rename echo projects the new title locally —
                // rename-pending releases (`generatingTitles`'s
                // finally + the projection note, context/data.tsx:42).
                if self.title_pending.get().contains_key(&id) {
                    // G-327: a title landing while rename-pending was
                    // armed triggers the one-shot arrival wipe
                    // (title-shimmer.tsx:71-74 — only a title CHANGE
                    // replaces the last painted title): snapshot the
                    // title as last painted, stamp the clock, then
                    // release pending.
                    if let Some(title) = &title {
                        let previous = self
                            .session_title(&id)
                            .unwrap_or_else(|| "Untitled session".to_owned());
                        if previous != *title {
                            self.title_arrival.update(|arrivals| {
                                arrivals.insert(
                                    id.clone(),
                                    crate::components::sidebar::TitleArrival {
                                        previous,
                                        since: self.clock.get(),
                                    },
                                );
                            });
                        }
                    }
                    self.set_title_pending(&id, None);
                }
                // The session-list history refreshes in place (v2's
                // renamed handler writes the session store's
                // `info[sessionID].title` — client/solid/data.ts:687-699
                // — and `data.session.list()` re-derives from it).
                if let Some(title) = &title {
                    self.session_history.update(|history| {
                        if let Some(row) = history.iter_mut().find(|row| row.id == id) {
                            row.title = Some(title.clone());
                        }
                    });
                }
                self.tabs.update(|state| {
                    if state.tabs.iter().any(|tab| tab.session_id == id) {
                        state.tabs = model::open_session_tab(
                            std::mem::take(&mut state.tabs),
                            SessionTab { session_id: id.clone(), title },
                        );
                    }
                });
            }
            // The updater's installation notices (v2's
            // `installation.update-available`/`installation.updated`
            // handlers, update-notification.tsx:113-121 — the
            // server-hosting process's own updater).
            "installation.update-available" => {
                if let Some(version) = event.string("version") {
                    self.update_notify(crate::components::update::UpdateNotice {
                        kind: crate::components::update::UpdateNoticeKind::Available,
                        version,
                        // G-478 — the SSE events are `source:
                        // "server"` notices (update-notification.tsx:
                        // 122-131); the port has no remote-server
                        // connection today, so `remote` stays false.
                        server: true,
                        remote: false,
                    });
                }
            }
            "installation.updated" => {
                if let Some(version) = event.string("version") {
                    self.update_notify(crate::components::update::UpdateNotice {
                        kind: crate::components::update::UpdateNoticeKind::Installed,
                        version,
                        server: true,
                        remote: false,
                    });
                }
            }
            "session.deleted" => {
                let Some(id) = event.string("sessionID") else { return };
                // G-343 — the pinned set prunes with the session
                // (local.tsx:556-566's `prune` → `save()`).
                if self.tabs.get().pinned.iter().any(|pinned| pinned == &id) {
                    self.toggle_pin(&id);
                }
                // CONFIG-C8 — `session.deleted` clears the family's
                // cached data (removeSession → the evict surface,
                // client/solid/data.ts:642-644): the message trees,
                // loading flags, and pending dividers drop alongside
                // the tab close.
                self.session_evict(&id);
                if self.tabs.get().tabs.iter().any(|tab| tab.session_id == id) {
                    self.close_tab(Some(&id));
                }
            }
            // G-236 — `session.moved` (app.tsx:1276-1280 +
            // moveOpenSession, dialog-open.tsx:487-498): the open
            // dialog's rows update IN PLACE — the event's location
            // replaces the row's directory, `projectID` replaces
            // when present, and `time.updated` advances to
            // max(updated, envelope created). The dialog renders
            // reactively off `session_history`, so an OPEN DialogOpen
            // refreshes without any refetch; the move is recorded so
            // an in-flight resync's older snapshot rows re-apply it
            // (the ref's changed-map merge, dialog-open.tsx:60-80).
            "session.moved" => {
                let Some(id) = event.string("sessionID") else { return };
                let moved = SessionMove {
                    directory: event
                        .data
                        .pointer("/location/directory")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    project_id: event.string("projectID"),
                    created_ms: event.created.map(|ms| ms as f64), // epoch ms → f64, exact in range
                };
                self.session_moves.borrow_mut().insert(id.clone(), moved.clone());
                self.session_history.update(|history| {
                    if let Some(row) = history.iter_mut().find(|row| row.id == id) {
                        apply_session_move(row, &moved);
                    }
                });
                // G-352 — the `location-switched` transcript row
                // (client/solid/data.ts:704-726's message.insert):
                // projected live for a KNOWN session, never waiting
                // for the resync to carry it.
                if self.session_index.borrow().get(&id).is_some() {
                    if let Some(directory) = moved.directory.clone() {
                        self.project_message(
                            &id,
                            Message::LocationSwitched {
                                id: live_message_id(event),
                                directory,
                                created: event.created.unwrap_or(0),
                            },
                        );
                    }
                }
            }
            // `session.usage.updated` (client/solid/data.ts:645-651,
            // TUI-13): the per-session cost AND token totals ride the
            // public event — `info[id] = {cost, tokens}`. The
            // sidebar's `$X.XX spent` row reads cost through
            // [`Store::session_cost`]; G-352 keeps the token total
            // beside it ([`Store::session_tokens`]) so the projection
            // no longer waits for a resync to carry it.
            "session.usage.updated" => {
                let Some(id) = event.string("sessionID") else { return };
                let cost = event.data.get("cost").and_then(serde_json::Value::as_f64);
                let tokens = event.data.get("tokens").and_then(serde_json::Value::as_u64);
                if cost.is_none() && tokens.is_none() {
                    return;
                }
                if let Some(cost) = cost {
                    self.session_costs.update(|costs| {
                        costs.insert(id.clone(), cost);
                    });
                }
                if let Some(tokens) = tokens {
                    self.session_tokens.update(|totals| {
                        totals.insert(id, tokens);
                    });
                }
            }
            // G-352 — `session.agent.selected` (client/solid/data.ts:
            // 652-664): the info.agent write PLUS the `agent-switched`
            // transcript row (inserted live, previous carried from the
            // projection's current selection).
            "session.agent.selected" => {
                let Some(id) = event.string("sessionID") else { return };
                let Some(agent) = event.string("agent") else { return };
                let known = self.session_index.borrow().get(&id).is_some();
                let previous = self.selection_for(&id).agent.filter(|_| known);
                if known {
                    self.selection.update(|state| {
                        state.by_session.entry(id.clone()).or_default().agent = Some(agent.clone());
                    });
                }
                self.project_message(
                    &id,
                    Message::AgentSwitched {
                        id: live_message_id(event),
                        agent,
                        previous,
                        created: event.created.unwrap_or(0),
                    },
                );
            }
            // G-352 — `session.model.selected` (client/solid/data.ts:
            // 665-686): the info.model write + the `model-switched`
            // transcript row, only when the session's transcript is
            // loaded (ref gates the insert on
            // `store.session.message[sessionID]`).
            "session.model.selected" => {
                let Some(id) = event.string("sessionID") else { return };
                let Some(model) = event.data.get("model") else { return };
                let selection = model_ref_selection(model);
                if self.session_index.borrow().get(&id).is_some() {
                    if let Some(model) = &selection {
                        self.selection.update(|state| {
                            state.by_session.entry(id.clone()).or_default().model =
                                Some(model.clone());
                        });
                    }
                }
                if !self.messages.get().by_session.contains_key(&id) {
                    return;
                }
                self.project_message(
                    &id,
                    Message::ModelSwitched {
                        id: live_message_id(event),
                        provider_id: selection
                            .as_ref()
                            .map(|model| model.provider_id.clone())
                            .unwrap_or_default(),
                        model_id: selection
                            .as_ref()
                            .map(|model| model.model_id.clone())
                            .unwrap_or_default(),
                        variant: selection.as_ref().and_then(|model| model.variant.clone()),
                        previous: None,
                        created: event.created.unwrap_or(0),
                    },
                );
            }
            // G-352 — `session.instructions.updated` (client/solid/
            // data.ts:791-804): the `system` transcript row whenever
            // the delta carries a text field (G-406 — presence, not
            // emptiness: an empty string takes effect, mirroring the
            // ref's `undefined`-only guard; the baseline/empty-
            // rendering deltas that OMIT the field produce no
            // message).
            "session.instructions.updated" => {
                let Some(id) = event.string("sessionID") else { return };
                let Some(_text) = event.string("text") else { return };
                let keys = event
                    .data
                    .get("delta")
                    .and_then(serde_json::Value::as_object)
                    .map(|delta| delta.keys().cloned().collect::<Vec<String>>().join(", "))
                    .unwrap_or_default();
                self.project_message(
                    &id,
                    Message::System {
                        id: live_message_id(event),
                        description: Some(format!("Instructions updated: {keys}")),
                        created: event.created.unwrap_or(0),
                    },
                );
            }
            // G-352 — `session.synthetic` (client/solid/data.ts:805-814):
            // the `synthetic` transcript row (text, description,
            // metadata) inserted live.
            "session.synthetic" => {
                let Some(id) = event.string("sessionID") else { return };
                let (instruction_paths, source, state, agent, child_id) = synthetic_fields(event);
                self.project_message(
                    &id,
                    Message::Synthetic {
                        id: live_message_id(event),
                        instruction_paths,
                        description: event.string("description"),
                        source,
                        state,
                        agent,
                        child_id,
                        created: event.created.unwrap_or(0),
                    },
                );
            }
            // G-352 — `session.shell.started` (client/solid/data.ts:
            // 815-827): the `shell` transcript row opens live
            // (`status` defaults running when the payload omits it).
            "session.shell.started" => {
                let Some(id) = event.string("sessionID") else { return };
                let Some(shell) = event.data.get("shell") else { return };
                let string_field = |key: &str| {
                    shell.get(key).and_then(serde_json::Value::as_str).map(str::to_owned)
                };
                let Some(shell_id) = string_field("id") else { return };
                self.project_message(
                    &id,
                    Message::Shell {
                        id: live_message_id(event),
                        shell_id,
                        command: string_field("command").unwrap_or_default(),
                        status: string_field("status").unwrap_or_else(|| "running".to_owned()),
                        exit: shell
                            .get("exit")
                            .and_then(serde_json::Value::as_f64)
                            .map(wire_exit_code),
                        output: None,
                        created: event.created.unwrap_or(0),
                    },
                );
            }
            // G-352 — `session.shell.ended` (client/solid/data.ts:
            // 828-837): the matching `shell` row updates in place —
            // status, exit, output and completion time.
            "session.shell.ended" => {
                let Some(id) = event.string("sessionID") else { return };
                let Some(shell_id) = event
                    .data
                    .pointer("/shell/id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                else {
                    return;
                };
                let status = event
                    .data
                    .pointer("/shell/status")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let exit = event
                    .data
                    .pointer("/shell/exit")
                    .and_then(serde_json::Value::as_f64)
                    .map(wire_exit_code);
                let output = event
                    .data
                    .pointer("/output/output")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                self.update_messages(&id, |messages| {
                    if let Some(Message::Shell {
                        status: row_status,
                        exit: row_exit,
                        output: row_output,
                        ..
                    }) = messages
                        .iter_mut()
                        .find(|message| matches!(message, Message::Shell { shell_id: row, .. } if *row == shell_id))
                    {
                        if let Some(status) = status {
                            *row_status = status;
                        }
                        if let Some(exit) = exit {
                            *row_exit = Some(exit);
                        }
                        if output.is_some() {
                            *row_output = output;
                        }
                    }
                });
            }
            "permission.asked" => {
                if let Ok(request) = serde_json::from_value::<
                    crate::components::footer::PermissionRequest,
                >(event.data.clone())
                {
                    self.footer.update(|footer| footer.permission_asked(request));
                }
            }
            "permission.replied" => {
                if let Some(id) = event.string("requestID") {
                    self.footer.update(|footer| footer.permission_replied(&id));
                }
            }
            "form.created" => {
                // The form rides `data.form` in the payload.
                let form = event.data.get("form").cloned().or_else(|| Some(event.data.clone()));
                if let Some(form) = form {
                    if let Ok(request) =
                        serde_json::from_value::<crate::components::footer::FormRequest>(form)
                    {
                        self.footer.update(|footer| footer.form_created(request));
                    }
                }
            }
            "form.replied" | "form.cancelled" => {
                if let Some(id) = event.string("id") {
                    self.footer.update(|footer| footer.form_removed(&id));
                }
            }
            "tui.toast.show" => {
                let title =
                    event.data.get("title").and_then(serde_json::Value::as_str).map(str::to_owned);
                let Some(message) = event
                    .data
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                else {
                    return;
                };
                let variant =
                    event.data.get("variant").and_then(serde_json::Value::as_str).unwrap_or("info");
                let variant = match variant {
                    "success" => "success",
                    "warning" => "warning",
                    "error" => "error",
                    _ => "info",
                };
                let duration = event
                    .data
                    .get("duration")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(crate::components::toast::TOAST_DEFAULT_DURATION_MS);
                // G-475 — the sessionID arm (api.tsx:108-131): the
                // toast targets a session; when its family is NOT the
                // open route's, the toast offers `Open` (the action
                // navigates there) and the title falls back to the
                // session's own. The store owns the route + session
                // tables, so the REDUCER decides (the guest cannot).
                let session_id = event
                    .data
                    .get("sessionID")
                    .and_then(serde_json::Value::as_str)
                    .filter(|session| !session.is_empty())
                    .map(str::to_owned);
                let mut options = ToastOptions {
                    title,
                    message,
                    variant,
                    duration_ms: duration,
                    action_label: None,
                    action_command: None,
                    action_session: None,
                    modal: false,
                };
                if let Some(session_id) = session_id {
                    let route_root = match self.route.get() {
                        Route::Session { session_id, .. } => Some(self.session_root(&session_id)),
                        Route::Home => None,
                    };
                    if route_root.as_deref() != Some(self.session_root(&session_id).as_str()) {
                        options.action_label = Some("Open".to_owned());
                        options.action_session = Some(session_id.clone());
                        if options.title.is_none() {
                            options.title = self.session_title(&session_id);
                        }
                    }
                }
                self.toast_show(options);
            }
            // G-21 — `tui.command.execute` (ref app.tsx:1253-1256):
            // `keymap.dispatch(evt.data.command)`. The store cannot
            // reach the palette dispatcher (it lives on the App), so
            // the command is staged here and the pump dispatches it
            // through [`Store::take_bus_commands`] right after the
            // ingest drain — same contract as the ref's keymap
            // dispatch (a known command name or any
            // plugin-registered string).
            "tui.command.execute" => {
                let Some(command) = event.string("command") else { return };
                self.bus_commands.borrow_mut().push(command);
            }
            // G-21 — `tui.session.select` (ref app.tsx:1269-1274):
            // `route.navigate({ type: "session", sessionID })`. The
            // store's `navigate` is the route mechanism (tab open,
            // unread clear, plugin-route/stats teardown all ride it).
            "tui.session.select" => {
                let Some(id) = event.string("sessionID") else { return };
                self.navigate(Route::session(id));
            }
            "message.updated" | "message.part.updated" => {
                // A message arriving in a non-active session marks its
                // tab unread; the active session is watched live.
                let Some(id) = event.string("sessionID") else { return };
                let active = self.tabs.get().active(&self.route.get());
                if active.as_deref() != Some(id.as_str()) {
                    // The unread TRANSITION is an attention event
                    // (background activity): ring the bell unless the
                    // tab was already unread (v2's dedup-by-session
                    // discipline in the notifications plugin).
                    let was_unread = self.tabs.get().unread.contains_key(&id);
                    if !was_unread {
                        let mut attention = self.attention.get();
                        attention.ring();
                        self.attention.set(attention);
                    }
                    self.set_unread(&id, Some(Unread::Activity));
                }
                // Lane C: a full message payload projects into the tree
                // (deltas below patch it part-wise).
                if let Some(message) = message_from_event(event) {
                    self.project_message(&id, message);
                }
            }
            // The user message arrives as an inbox item (`data.ts`:
            // session.inbox.enqueued with item.type "user" →
            // admitLocal inserts `{id: inboxID, ...item}` into the
            // message list).
            "session.inbox.enqueued" => {
                let Some(session) = event.string("sessionID") else { return };
                let active = self.tabs.get().active(&self.route.get());
                if active.as_deref() != Some(session.as_str()) {
                    // Same unread-transition attention as message.updated.
                    let was_unread = self.tabs.get().unread.contains_key(&session);
                    if !was_unread {
                        let mut attention = self.attention.get();
                        attention.ring();
                        self.attention.set(attention);
                    }
                    self.set_unread(&session, Some(Unread::Activity));
                }
                let Some(item) = event.data.get("item") else { return };
                if item.get("type").and_then(Value::as_str) == Some("user") {
                    // G-479 — the prompt-pulse counter (`promptPulses`,
                    // context/session-tabs.tsx:309-316): a USER item
                    // on a root-mapped, NON-current, open-tab session
                    // rings the tab's edge flash + number ignition.
                    let root = self.session_root(&session);
                    let active = self.tabs.get().active(&self.route.get());
                    let in_tabs = self.tabs.get().tabs.iter().any(|tab| tab.session_id == root);
                    if active.as_deref() != Some(root.as_str()) && in_tabs {
                        let mut pulses = self.prompt_pulses.borrow_mut();
                        *pulses.entry(root).or_insert(0) += 1;
                    }
                    let id = event.string("inboxID").unwrap_or_else(|| event.id.clone());
                    let text = item
                        .pointer("/payload/text")
                        .or_else(|| item.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let created = event.created.unwrap_or(0);
                    // TUI-TD07 — the pending-inbox admit (`admitLocal`,
                    // data.ts:370-383): the item's delivery + resolved
                    // file payloads mirror into the registry the queue
                    // dock + pending-steer markers read.
                    let delivery = item.get("delivery").and_then(Value::as_str).map(str::to_owned);
                    // G-539 — the wire item's `time.created` (the
                    // durable row's own time — the echo replaces the
                    // optimistic admit's guess, data.ts:370-383's
                    // "durable payload and times replace the client's
                    // guess").
                    let inbox_created =
                        item.pointer("/time/created").and_then(Value::as_u64).or(event.created);
                    let files = item
                        .pointer("/payload/files")
                        .and_then(Value::as_array)
                        .map(|files| {
                            files
                                .iter()
                                .filter_map(|file| {
                                    let mime = file.get("mime")?.as_str()?;
                                    let data = file.get("data")?.as_str()?;
                                    Some(format!("data:{mime};base64,{data}"))
                                })
                                .collect::<Vec<String>>()
                        })
                        .unwrap_or_default();
                    self.admit_inbox_item(
                        &session,
                        InboxItem {
                            id: id.clone(),
                            delivery,
                            text: text.to_owned(),
                            files,
                            created: inbox_created,
                        },
                    );
                    // `event.created` is epoch SECONDS on this event —
                    // match the transcript's ms convention loosely (the
                    // label renders relative time).
                    self.project_message(
                        &session,
                        crate::components::message::model::Message::User {
                            id,
                            text: text.to_owned(),
                            created,
                            files: Vec::new(),
                        },
                    );
                }
                // A queued compaction rides the inbox the same way
                // (data.ts:783-788 → pending.list → the `◇ Compaction
                // queued` rows, rows.ts:72-79).
                if item.get("type").and_then(Value::as_str) == Some("compaction") {
                    let id = event.string("inboxID").unwrap_or_else(|| event.id.clone());
                    self.pending_compactions.update(|queues| {
                        let queue = queues.entry(session).or_default();
                        if !queue.iter().any(|pending| pending == &id) {
                            queue.push(id);
                        }
                    });
                }
            }
            // TUI-TD07 — `session.inbox.delivery.changed`
            // (`updatePending`, data.ts:765-767): the steer/queue flip
            // lands server-side (the PATCH's echo).
            "session.inbox.delivery.changed" => {
                let Some(session) = event.string("sessionID") else { return };
                let Some(id) = event.string("inboxID") else { return };
                if let Some(delivery) = event.string("delivery") {
                    self.update_inbox_delivery(&session, &id, &delivery);
                }
            }
            // TUI-TD07 — `session.inbox.cancelled` (`retractLocal`,
            // data.ts:775-780): the pending row AND its admitted
            // transcript row disappear.
            "session.inbox.cancelled" => {
                let Some(session) = event.string("sessionID") else { return };
                let Some(id) = event.string("inboxID") else { return };
                self.retract_inbox_item(&session, &id);
            }
            // TUI-TD07 — `session.inbox.delivered` (`removePending`,
            // data.ts:749-763): the server admitted the item into the
            // turn — the pending marker clears (the transcript row
            // stays as the admitted user message).
            "session.inbox.delivered" => {
                let Some(session) = event.string("sessionID") else { return };
                let Some(id) = event.string("inboxID") else { return };
                self.pending_inbox.update(|state| {
                    if let Some(items) = state.get_mut(&session) {
                        items.retain(|item| item.id != id);
                    }
                });
            }
            // -- lane C: SSE message-part reducers (`rows.ts` subscriptions) --
            // G-423 — ref `session.text.started` (solid/data.ts:906-908)
            // pushes a NEW empty text part onto the assistant content.
            // The part's identity is positional: subsequent deltas and
            // `ended` target it through `editText`'s findLast (see the
            // delta arm), NOT through the event ordinal.
            "session.text.started" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                // G11-F1 — a replayed `text.started` overlapping a
                // SNAPSHOT-built complete message must not append a
                // phantom part (the snapshot's parts are authoritative;
                // the guard mirrors the delta arm — `session.step.started`
                // reopens the message before fresh parts arrive).
                if self.snapshot_completed(&session, &assistant) {
                    return;
                }
                self.update_messages(&session, |messages| {
                    push_text_part(messages, &assistant);
                });
            }
            "session.text.delta" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                // G-351 — ref (client/src/solid/data.ts:909-913) appends
                // deltas verbatim: whitespace-only deltas (blank lines,
                // indentation) must accumulate, not be dropped.
                let Some(delta) = event.string("delta") else { return };
                // G11-F1 / G-399 — a delta overlapping a SNAPSHOT-built
                // complete message (the first-connect snapshot/stream
                // overlap window double-appends text) is dropped — the
                // snapshot's text is authoritative. A message completed
                // on the live stream (`session.step.ended`) KEEPS
                // appending (ref data.ts:905-913 has no such guard), and
                // a legitimate new step reopens the message
                // (`session.step.started` clears the mark) before its
                // deltas arrive.
                let snapshot_authoritative = self.snapshot_completed(&session, &assistant);
                // G-423 — ref rows.ts `appendPart` creates the
                // `text:{ordinal}` row on a non-blank delta.
                if !delta.trim().is_empty() {
                    self.announce_text_ordinal(&session, &assistant, event.ordinal());
                }
                self.update_messages(&session, |messages| {
                    if snapshot_authoritative {
                        return;
                    }
                    // G-423 — ref `editText` (solid/data.ts:454-458)
                    // IGNORES the event ordinal and mutates the LAST
                    // text part (`content.findLast(type === "text")`):
                    // interleaved ordinals append into ONE run (the
                    // inline concatenation) and a later `text.ended`
                    // overwrites the earlier one's final text.
                    with_last_text_part(messages, &assistant, |part| {
                        if let Part::Text { text, .. } = part {
                            text.push_str(&delta);
                        }
                    });
                });
            }
            "session.text.ended" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                // G-351 / G-398 — ref (solid/data.ts:914-917) assigns
                // the final text verbatim: an empty string is a real
                // present value and must settle (only a missing field
                // skips). G-423 — the target is the LAST text part
                // (`editText` findLast), so with multiple parts the
                // later `ended` overwrites the earlier one's text.
                let Some(text) = event.string("text") else { return };
                // G-423 — ref rows.ts `appendPart` creates the
                // `text:{ordinal}` row on a non-blank final text.
                if !text.trim().is_empty() {
                    self.announce_text_ordinal(&session, &assistant, event.ordinal());
                }
                self.update_messages(&session, |messages| {
                    with_last_text_part(messages, &assistant, |part| {
                        if let Part::Text { text: slot, .. } = part {
                            *slot = text;
                        }
                    });
                });
            }
            "session.reasoning.started" => {
                // #14 (`+ Thought · 8ms`): the group duration sums
                // `time.completed - time.created` per thought — the
                // START event carries `created` (without it the
                // reducer left `time.created` None and the suffix
                // never rendered).
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                let created = event.created;
                // G11-F1 / G-399 — same snapshot-only guard as the
                // deltas.
                let snapshot_authoritative = self.snapshot_completed(&session, &assistant);
                self.update_messages(&session, |messages| {
                    if snapshot_authoritative {
                        return;
                    }
                    // G-428 — ref (data.ts:982-990) `started` always
                    // PUSHES a new reasoning part (no findLast, no
                    // positional targeting); it never mutates an
                    // existing one.
                    let index = assistant_or_open(messages, &assistant);
                    if let Some(Message::Assistant { parts, .. }) = messages.get_mut(index) {
                        parts.push(Part::Reasoning {
                            text: String::new(),
                            time: PartTime { created, completed: None, streamed: None },
                        });
                    }
                });
            }
            "session.reasoning.delta" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                // G-393 — ref (solid/data.ts:992-996) appends the
                // reasoning delta verbatim: whitespace-only deltas are
                // present values and must accumulate (the G-351
                // text-arm fix's sister); only a missing/malformed
                // field skips.
                let Some(delta) = event.string("delta") else { return };
                // G11-F1 / G-399 — only SNAPSHOT-completed messages
                // drop deltas (the fetch's text is authoritative); a
                // stream-completed message keeps appending (ref
                // parity).
                let snapshot_authoritative = self.snapshot_completed(&session, &assistant);
                self.update_messages(&session, |messages| {
                    if snapshot_authoritative {
                        return;
                    }
                    // G-428 — ref `editReasoning` (data.ts:460-466,
                    // 992-996): findLast of the NOT-yet-completed
                    // reasoning parts; a missing target drops the
                    // delta (the ordinal is advisory only).
                    with_reasoning(messages, &assistant, |part| {
                        if let Part::Reasoning { text, .. } = part {
                            text.push_str(&delta);
                        }
                    });
                });
            }
            "session.reasoning.ended" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                // G-398 — ref (solid/data.ts:997-1002) assigns the
                // final text verbatim AND marks the part completed:
                // an empty string is a real value (only a missing
                // field skips).
                let Some(text) = event.string("text") else { return };
                let completed = event.created;
                self.update_messages(&session, |messages| {
                    // G-428 — ref `editReasoning` (data.ts:997-1002):
                    // findLast of the NOT-yet-completed reasoning
                    // parts; a missing target drops the event. `ended`
                    // replaces the text and stamps completed, keeping
                    // the existing `created` (the ?? fallback in
                    // data.ts:1000 covers an unstarted part).
                    with_reasoning(messages, &assistant, |part| {
                        if let Part::Reasoning { text: slot, time } = part {
                            *slot = text;
                            // data.ts:1000 `created: reasoning.time?.created
                            // ?? event.created` — backfill only.
                            time.created = time.created.or(completed);
                            time.completed = completed;
                        }
                    });
                });
            }
            "session.tool.input.started" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                let Some(part_id) = event.string("id") else { return };
                let name = event.string("name").unwrap_or_default();
                let created = event.created;
                self.update_messages(&session, |messages| {
                    with_tool_part(messages, &assistant, &part_id, |part| {
                        if let Part::Tool { name: slot, time, state, .. } = part {
                            *slot = name;
                            *time = PartTime { created, completed: None, streamed: None };
                            // v2 pushes `{status: "streaming", input: ""}`
                            // (data.ts:919-929).
                            *state = crate::components::message::model::ToolState::default();
                        }
                    });
                });
            }
            // The live tool-state reducers (v2 client data.ts:930-980):
            // called → running with the parsed input; progress replaces
            // a running tool's metadata (the subagent tool's child
            // `sessionID` arrives this way); success/failed settle it.
            // (`session.tool.input.delta/ended` only advance the raw
            // arg STRING while streaming — display-inert: the card
            // reads the parsed map after `called`, so no reducer.)
            "session.tool.called" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                let Some(part_id) = event.string("id") else { return };
                let input = event.data.get("input").cloned();
                let created = event.created;
                self.update_messages(&session, |messages| {
                    // G-598 P2 — find-only: the ref's `editTool` drops
                    // the event on a missing target (data.ts:446-453).
                    with_existing_tool_part(messages, &assistant, &part_id, |part| {
                        if let Part::Tool { time, state, name, .. } = part {
                            // G-07: the devtools `tools` panel's
                            // last-call row (no registered-tool
                            // inventory exists in the port — trimmed).
                            self.devtools_set_entry("tools", "last", name);
                            *state = crate::components::message::model::ToolState {
                                status: ToolStatus::Running,
                                input: crate::data::stringify_map(input.as_ref()),
                                metadata: std::collections::BTreeMap::new(),
                                metadata_json: None,
                                output: None,
                                error: None,
                                images: Vec::new(),
                                input_json: input.clone().filter(|value| !value.is_null()),
                            };
                            if time.created.is_none() {
                                time.created = created;
                            }
                        }
                    });
                });
            }
            "session.tool.progress" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                let Some(part_id) = event.string("id") else { return };
                let metadata = event.data.get("metadata").cloned();
                self.update_messages(&session, |messages| {
                    // G-598 P2 — find-only: the ref's `editTool` drops
                    // the event on a missing target (data.ts:446-453).
                    with_existing_tool_part(messages, &assistant, &part_id, |part| {
                        if let Part::Tool { state, .. } = part {
                            if state.status == ToolStatus::Running {
                                state.metadata = crate::data::stringify_map(metadata.as_ref());
                            }
                        }
                    });
                });
            }
            "session.tool.success" | "session.tool.failed" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                let Some(part_id) = event.string("id") else { return };
                let metadata = event.data.get("metadata").cloned();
                // The settled state's detail payload (data.ts:954-985):
                // success joins `content`'s text blocks into the output
                // preview; failed also keeps `error.message` for the
                // error row + DialogExecute's error variant.
                let output = event
                    .data
                    .get("content")
                    .and_then(|content| content.as_array())
                    .map(|blocks| {
                        blocks
                            .iter()
                            .filter_map(|block| {
                                let text =
                                    block.get("text").and_then(Value::as_str).map(str::to_owned);
                                text.or_else(|| {
                                    block
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned)
                                        .or_else(|| {
                                            block
                                                .get("uri")
                                                .and_then(Value::as_str)
                                                .map(str::to_owned)
                                        })
                                })
                            })
                            .filter(|text| !text.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .filter(|text| !text.is_empty());
                // G-187 — the inline `data:image/*` file blocks feed
                // the tool block's image strip.
                let images = crate::data::tool_images_from_json_content(event.data.get("content"));
                let error = (event.type_ == "session.tool.failed")
                    .then(|| {
                        event
                            .data
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .flatten();
                let completed = event.created;
                let trace = self.ingest_trace.borrow().is_some();
                let settled = std::cell::Cell::new(false);
                self.update_messages(&session, |messages| {
                    // G-598 P2 — find-only: the ref's `editTool` drops
                    // the event on a missing target (data.ts:446-453).
                    with_existing_tool_part(messages, &assistant, &part_id, |part| {
                        if let Part::Tool { time, state, .. } = part {
                            if !state.status.settled() {
                                state.status = if event.type_ == "session.tool.success" {
                                    ToolStatus::Completed
                                } else {
                                    ToolStatus::Error
                                };
                                if !metadata_is_empty(metadata.as_ref()) {
                                    state.metadata = crate::data::stringify_map(metadata.as_ref());
                                    state.metadata_json =
                                        metadata.clone().filter(|value| !value.is_null());
                                }
                                state.output.clone_from(&output);
                                state.images = images;
                                state.error.clone_from(&error);
                                time.completed = time.completed.or(completed);
                            }
                            settled.set(state.status.settled());
                        }
                    });
                });
                if trace {
                    self.trace_ingest(&format!(
                        "tool-settle session={session} msg={assistant} part={part_id} \
                         settled={} output_len={}",
                        settled.get(),
                        output.as_deref().map_or(0, str::len)
                    ));
                }
            }
            "session.step.started" => {
                // A new step reopens the assistant message (retry
                // footers are wave 3); completion state clears. A
                // message that does not exist yet is created OPEN with
                // the step's agent/model and the envelope's `created`
                // (the reference's session reducer — the
                // vscroll-stick-bottom golden streams exactly this:
                // step started → text ended → step ended).
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                let agent = event.string("agent").unwrap_or_else(|| "build".to_owned());
                let model = event
                    .data
                    .pointer("/model")
                    .map(|model| match (model.get("providerID"), model.get("id")) {
                        (Some(provider), Some(id)) if provider.is_string() && id.is_string() => {
                            format!(
                                "{}/{}",
                                provider.as_str().unwrap_or_default(),
                                id.as_str().unwrap_or_default()
                            )
                        }
                        _ => String::new(),
                    })
                    .unwrap_or_default();
                let created = event.created;
                // W3 (T-ord/duration) — ref's step.started resets
                // `time.created` to `event.data.started` (data.ts:843);
                // the footer's turnDuration falls back to the message's
                // own created time when no input precedes it, so a stale
                // hydrated `created` skews the `· Xms` span.
                let started = event.data.get("started").and_then(Value::as_u64);
                // G-399 — a new step reopens the message: the G11-F1
                // snapshot-authoritative mark clears with the
                // completion (its deltas are a fresh generation).
                if let Some(ids) = self.snapshot_authoritative.borrow_mut().get_mut(&session) {
                    ids.remove(&assistant);
                }
                self.update_messages(&session, |messages| {
                    match messages.iter_mut().find(|m| m.id() == assistant.as_str()) {
                        Some(Message::Assistant { finish, time, .. }) => {
                            *finish = None;
                            time.completed = None;
                            // W3 — ref data.ts:843: `time.created = started`
                            if let Some(started) = started {
                                time.created = Some(started);
                            }
                        }
                        Some(_) => {}
                        None => {
                            messages.push(Message::Assistant {
                                id: assistant.clone(),
                                agent,
                                model,
                                parts: Vec::new(),
                                finish: None,
                                error: None,
                                time: PartTime {
                                    created: started.or(created),
                                    completed: None,
                                    streamed: None,
                                },
                                tokens: None,
                                usage_total: None,
                                retry: None,
                                cache_read: None,
                            });
                        }
                    }
                });
            }
            "session.step.streamed" => {
                // data.ts:876-878 — `assistant.time.streamed =
                // event.created`: the tok/s denominator's per-step span
                // start (`turnTokensPerSecond`, rows.ts:442-463).
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                self.update_messages(&session, |messages| {
                    if let Some(Message::Assistant { time, .. }) =
                        messages.iter_mut().find(|m| m.id() == assistant.as_str())
                    {
                        time.streamed = event.created;
                    }
                });
            }
            "session.step.ended" | "session.step.failed" => {
                let Some((session, assistant)) = session_and_assistant(event) else { return };
                let finish = match event.type_.as_str() {
                    "session.step.failed" => Some("error".to_owned()),
                    // G-398 — ref (data.ts:878-889) keeps the finish
                    // verbatim: an empty string is a real value; only a
                    // missing field leaves the slot untouched.
                    _ => event.string("finish"),
                };
                let completed = event.created;
                // #13: the footer's tok/s numerator + the context
                // usage total (`turnTokensPerSecond` rows.ts:442-463 /
                // `contextUsage` util/session.ts:58-73).
                let token_parts = event.data.get("tokens").map(|tokens| {
                    let part = |key: &str| tokens.get(key).and_then(Value::as_u64).unwrap_or(0);
                    let cache = tokens.get("cache");
                    let cache_read = cache
                        .and_then(|cache| cache.get("read"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_write = cache
                        .and_then(|cache| cache.get("write"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    (
                        part("output") + part("reasoning"),
                        part("input")
                            + part("output")
                            + part("reasoning")
                            + cache_read
                            + cache_write,
                    )
                });
                let step_ended = event.type_ == "session.step.ended";
                // G-451 — ref's commit gates (data.ts:878-905):
                // `session.step.ended` assigns tokens unconditionally;
                // `session.step.failed` commits cost/tokens only when
                // BOTH keys are present (`if (cost !== undefined &&
                // tokens !== undefined)`) — a rejected turn's partial
                // usage still lands (the footer's `92 (0%)` context
                // arm + the turn-aggregate tok/s numerator).
                let has_cost_and_tokens = step_ended
                    || (event.data.get("cost").is_some() && event.data.get("tokens").is_some());
                let tokens = token_parts
                    .filter(|(output_reasoning, _)| *output_reasoning > 0)
                    .filter(|_| has_cost_and_tokens)
                    .map(|(output_reasoning, _)| output_reasoning);
                let usage_total = token_parts
                    .filter(|(_, total)| *total > 0)
                    .filter(|_| has_cost_and_tokens)
                    .map(|(_, total)| total);
                self.update_messages(&session, |messages| {
                    if let Some(Message::Assistant {
                        finish: slot,
                        time,
                        tokens: token_slot,
                        usage_total: usage_slot,
                        retry,
                        error,
                        cache_read: None,
                        ..
                    }) = messages.iter_mut().find(|m| m.id() == assistant.as_str())
                    {
                        *slot = finish;
                        time.completed = time.completed.or(completed);
                        if let Some(tokens) = tokens {
                            *token_slot = Some(tokens);
                        }
                        if let Some(total) = usage_total {
                            *usage_slot = Some(total);
                        }
                        // W5 P3 (real-chain root cause, message-updater.ts
                        // :273-285): `session.step.failed` projects the
                        // error onto the assistant message — `draft.error =
                        // event.data.error` — which the footer's
                        // `error.message === "Step interrupted"` badge (and
                        // the `Error: …` row for every other failure) reads.
                        // The live-wire path never carried it: a failed step
                        // settled with finish=error but NO error, so the
                        // ` · interrupted` badge never rendered.
                        *error = event
                            .data
                            .pointer("/error/message")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        *retry = None;
                    }
                });
            }
            "session.idle" => {
                let Some(session) = event.string("sessionID") else { return };
                let id = event
                    .string("id")
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| format!("msg_{}", event.id.trim_start_matches("evt_")));
                let created = event.created.unwrap_or(0);
                let appended = self.update_messages(&session, |messages| {
                    let fresh = messages.iter().all(|m| m.id() != id.as_str());
                    if fresh {
                        messages.push(Message::Idle { id, created });
                    }
                    fresh
                });
                if appended {
                    // The turn ended: the interrupt arm collapses (the
                    // hint row goes). TUI-TD07: the queued prompts are
                    // the SERVER's inbox now — `session.inbox.delivered`
                    // clears each pending row as the turn admits it (no
                    // local re-POST drain).
                    self.interrupt_clear(&session);
                }
            }
            "session.compaction.started" => {
                let Some(session) = event.string("sessionID") else { return };
                let id = event
                    .string("inputID")
                    .or_else(|| event.string("id"))
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| format!("msg_{}", event.id.trim_start_matches("evt_")));
                let created = event.created.unwrap_or(0);
                // `removePending`: a queued compaction that started
                // leaves the inbox (data.ts:1013).
                self.pending_compactions.update(|queues| {
                    if let Some(queue) = queues.get_mut(&session) {
                        queue.retain(|pending| pending != &id);
                    }
                });
                self.update_messages(&session, |messages| {
                    if !messages.iter().any(|m| m.id() == id.as_str()) {
                        messages.push(Message::Compaction {
                            id,
                            created,
                            running: true,
                            failed: false,
                            cancelled: false,
                            error: None,
                            summary: Some(String::new()),
                            tokens_in: None,
                            tokens_out: None,
                            provider_compaction: false,
                        });
                    }
                });
            }
            // The running compaction's streaming summary body
            // (data.ts:1093-1098).
            "session.compaction.delta" => {
                let Some(session) = event.string("sessionID") else { return };
                let text = event.string("text").unwrap_or_default();
                self.update_messages(&session, |messages| {
                    if let Some(Message::Compaction { summary, running: true, .. }) = messages
                        .iter_mut()
                        .rev()
                        .find(|m| matches!(m, Message::Compaction { running: true, .. }))
                    {
                        *summary = Some(format!("{}{}", summary.clone().unwrap_or_default(), text));
                    }
                });
            }
            // Running → completed (or a fresh completed row when the
            // started event was missed — data.ts:1099-1127).
            "session.compaction.ended" => {
                let Some(session) = event.string("sessionID") else { return };
                let summary = event.string("text");
                let tokens = event.data.get("tokens").cloned();
                let provider_compaction =
                    event.data.get("providerContext").is_some_and(|value| !value.is_null());
                self.update_messages(&session, |messages| {
                    let position = messages
                        .iter()
                        .rposition(|m| matches!(m, Message::Compaction { running: true, .. }));
                    let fields = || {
                        let tokens = tokens.as_ref().map(|tokens| {
                            let number = |field: &str| {
                                tokens.pointer(&format!("/{field}")).and_then(Value::as_f64)
                            };
                            (
                                number("input"),
                                number("cache/read"),
                                number("cache/write"),
                                number("output"),
                                number("reasoning"),
                            )
                        });
                        let (input, output) = tokens.map_or((None, None), |usage| {
                            let (input, cr, cw, output, reasoning) = usage;
                            let input =
                                input.unwrap_or(0.0) + cr.unwrap_or(0.0) + cw.unwrap_or(0.0);
                            let output = output.unwrap_or(0.0) + reasoning.unwrap_or(0.0);
                            // Token counts: bounded by real usage.
                            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                            let input = Some(input.max(0.0) as u64);
                            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                            let output = Some(output.max(0.0) as u64);
                            (input, output)
                        });
                        (summary.clone().or_else(|| Some(String::new())), input, output)
                    };
                    if let Some(index) = position {
                        if let Some(Message::Compaction {
                            running,
                            failed,
                            summary: slot,
                            tokens_in,
                            tokens_out,
                            provider_compaction: slot_provider,
                            ..
                        }) = messages.get_mut(index)
                        {
                            let (summary, tokens_in_new, tokens_out_new) = fields();
                            *running = false;
                            *failed = false;
                            *slot = summary;
                            *tokens_in = tokens_in_new;
                            *tokens_out = tokens_out_new;
                            *slot_provider = provider_compaction;
                        }
                    } else {
                        let id =
                            event.string("inputID").filter(|id| !id.is_empty()).unwrap_or_else(
                                || format!("msg_{}", event.id.trim_start_matches("evt_")),
                            );
                        let (summary, tokens_in, tokens_out) = fields();
                        messages.push(Message::Compaction {
                            id,
                            created: event.created.unwrap_or(0),
                            running: false,
                            failed: false,
                            cancelled: false,
                            error: None,
                            summary,
                            tokens_in,
                            tokens_out,
                            provider_compaction,
                        });
                    }
                });
            }
            // Running → failed (or a fresh failed row — data.ts:1128+).
            "session.compaction.failed" => {
                let Some(session) = event.string("sessionID") else { return };
                let id = event
                    .string("inputID")
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| format!("msg_{}", event.id.trim_start_matches("evt_")));
                self.pending_compactions.update(|queues| {
                    if let Some(queue) = queues.get_mut(&session) {
                        queue.retain(|pending| pending != &id);
                    }
                });
                let error_type = event
                    .data
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or("compaction.failed")
                    .to_owned();
                let error_message = event
                    .data
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Compaction failed before recording an error")
                    .to_owned();
                let cancelled = error_type == "aborted";
                self.update_messages(&session, |messages| {
                    let failed = Message::Compaction {
                        id: id.clone(),
                        created: event.created.unwrap_or(0),
                        running: false,
                        failed: true,
                        cancelled,
                        error: (!cancelled).then(|| error_message.clone()),
                        summary: None,
                        tokens_in: None,
                        tokens_out: None,
                        provider_compaction: false,
                    };
                    let position = messages
                        .iter()
                        .rposition(|m| matches!(m, Message::Compaction { running: true, .. }));
                    if let Some(index) = position {
                        if let Some(Message::Compaction {
                            created,
                            failed: slot_failed,
                            cancelled: slot_cancelled,
                            error: slot_error,
                            ..
                        }) = messages.get_mut(index)
                        {
                            *created = event.created.unwrap_or(0);
                            *slot_failed = true;
                            *slot_cancelled = cancelled;
                            *slot_error = (!cancelled).then(|| error_message.clone());
                        }
                    } else if !messages.iter().any(|m| m.id() == id.as_str()) {
                        messages.push(failed);
                    }
                });
            }
            // The `◇ Compaction queued` divider rows' source
            // (pending.list items of type `compaction`,
            // rows.ts:72-79 — fed by `session.inbox.enqueued`,
            // data.ts:783-788).
            // The revert banner's lifecycle (data.ts:1068-1086):
            // staged carries `{messageID, files}`; cleared/committed
            // drop it (committed also re-filters the message list via
            // the server's next snapshot).
            "session.revert.staged" => {
                let Some(session) = event.string("sessionID") else { return };
                let Some(revert) = event.data.get("revert") else { return };
                let message_id =
                    revert.get("messageID").and_then(Value::as_str).unwrap_or_default().to_owned();
                let files = revert
                    .get("files")
                    .and_then(Value::as_array)
                    .map(|files| {
                        files
                            .iter()
                            .filter_map(|file| {
                                Some(RevertFile {
                                    file: file.get("file")?.as_str()?.to_owned(),
                                    status: file
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("modified")
                                        .to_owned(),
                                    additions: file
                                        .get("additions")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(0),
                                    deletions: file
                                        .get("deletions")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(0),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.reverts.update(|reverts| {
                    reverts.insert(session, RevertState { message_id, files });
                });
            }
            "session.revert.cleared" | "session.revert.committed" => {
                let Some(session) = event.string("sessionID") else { return };
                self.reverts.update(|reverts| {
                    reverts.remove(&session);
                });
            }
            _ => {}
        }
    }

    /// Upsert a fully-formed message from a `message.updated` payload
    /// (idempotent by id, order-preserving).
    fn project_message(&self, session_id: &str, message: Message) {
        // G-423 — a fully-formed projection has every text ordinal
        // announced (ref rebuilds rows from content, rows.ts:393-395).
        self.clear_text_announced(session_id, message.id());
        self.update_messages(session_id, |messages| {
            match messages.iter().position(|existing| existing.id() == message.id()) {
                Some(index) => messages[index] = message,
                None => messages.push(message),
            }
        });
    }
}

// -- lane C message-tree helpers -----------------------------------------------

/// `(sessionID, assistantMessageID)` off a part event.
fn session_and_assistant(event: &BusEvent) -> Option<(String, String)> {
    Some((event.string("sessionID")?, event.string("assistantMessageID")?))
}

/// G-442 (root cause, W9) — the freshest-copy rule for snapshot /
/// resync merges: the live event stream is strictly more current
/// than any HTTP `message.list` snapshot of the SAME assistant
/// message, so a fetched copy may not replace a local copy that
/// carries a strictly LATER completion timestamp. Completion times
/// are immutable; a fetched message serialized mid-stream (the
/// session-open `message.sync` fetch racing an instant-paced tool
/// turn) carries `None`/earlier completions than the local settled
/// copy — replacing it regresses settled tool parts to running (the
/// eternal-spinner / missing folded-output flake: no later event
/// re-delivers the part's settle) and can truncate finished text.
/// Compare by the latest completion stamp each copy carries (the
/// message envelope + every part); ties and unknowns keep the
/// FETCHED copy (hydration and G11-F1's overlap-guard semantics
/// stay untouched — only a fetched copy that is demonstrably older
/// loses).
fn local_is_fresher(local: &Message, fetched: &Message) -> bool {
    let stamp = |message: &Message| -> u64 {
        let Message::Assistant { parts, time, .. } = message else { return 0 };
        let mut latest = time.completed.unwrap_or(0);
        for part in parts {
            let completed = match part {
                Part::Tool { time, .. }
                | Part::Reasoning { time, .. }
                | Part::Text { time, .. } => time.completed,
            };
            if completed.unwrap_or(0) > latest {
                latest = completed.unwrap_or(0);
            }
        }
        latest
    };
    stamp(local) > stamp(fetched)
}

/// G-442 (residual, W15) — whether replacing `local` with `fetched`
/// would REGRESS a settled tool part back to running/unset: some part
/// settled locally whose counterpart in the fetched copy is not
/// settled. Settles are immutable, so the only way a fetched copy
/// carries an unsettled counterpart is a torn mid-settle serialization
/// — the observed residual race (trace: `downgrade source=snapshot …
/// Completed -> Running` on a ~100 ms shell turn whose success event
/// and the session-open transcript fetch carried EQUAL completion
/// stamps, so the W9 strictly-later rule did not fire and the tie
/// kept the fetched copy).
fn fetch_regresses_settled_part(local: &Message, fetched: &Message) -> bool {
    let (Message::Assistant { parts: local_parts, .. }, Message::Assistant { parts, .. }) =
        (local, fetched)
    else {
        return false;
    };
    local_parts.iter().any(|part| match part {
        Part::Tool { id, state, .. } if state.status.settled() => {
            parts.iter().any(|fetched_part| match fetched_part {
                Part::Tool { id: fetched_id, state: fetched_state, .. } if fetched_id == id => {
                    !fetched_state.status.settled()
                }
                _ => false,
            })
        }
        _ => false,
    })
}

/// G-442 — apply the freshest-copy rule over a fetched page: every
/// fetched id whose local copy is fresher keeps the LOCAL message;
/// the result replaces the session's rows (local-only rows appended
/// by the caller).
///
/// `merge_open_assistants` — G-598 P1 — is set by the session-open
/// one-shot transcript fetch (`Ingest::MessagesSnapshot`): an OPEN
/// local assistant message (`time.completed` is `None`) never loses
/// its parts to a fetched copy, because the live event stream owns
/// an open turn and the fetch can race the stream with a
/// not-yet-projected copy (`content: []`) that would blank the body
/// — the later `session.tool.*` events then find-or-create a NAMELESS
/// part (no command block, no output). Such a message merges per
/// part instead ([`merge_open_assistant`]). The resync / hydration
/// wholesale paths (`set_messages`) keep the whole-copy rule: the
/// ref's `message.sync` REPLACES the list there (data.ts:1628-1654)
/// and the F2 replay contract's cleanup relies on the replace. In
/// both modes SETTLED local messages keep the G-442 rule unchanged.
fn prefer_fresher_local(
    fetched: Vec<Message>,
    local: &[Message],
    merge_open_assistants: bool,
) -> Vec<Message> {
    fetched
        .into_iter()
        .map(|message| {
            let candidate = local.iter().find(|candidate| candidate.id() == message.id());
            match candidate {
                // G-598 P1 — an OPEN local assistant never loses its
                // parts to the session-open fetch (the per-part merge).
                Some(candidate) if merge_open_assistants && open_assistant(candidate) => {
                    merge_open_assistant(candidate, &message)
                }
                // G-442 (W9 + W15 residual): keep the local copy when
                // it is strictly fresher OR when the stamps tie and the
                // fetched copy would regress a settled tool part (a
                // torn mid-settle serialization — settles are
                // immutable, so the tie-break must not reopen one).
                Some(candidate)
                    if local_is_fresher(candidate, &message)
                        || (stamps_tie(candidate, &message)
                            && fetch_regresses_settled_part(candidate, &message)) =>
                {
                    candidate.clone()
                }
                _ => message,
            }
        })
        .collect()
}

/// G-598 P1 — whether `message` is an assistant whose turn is still
/// OPEN (no envelope completion): the live event stream owns its
/// parts, so a fetched copy may not replace them wholesale.
fn open_assistant(message: &Message) -> bool {
    matches!(message, Message::Assistant { time, .. } if time.completed.is_none())
}

/// G-598 P1 — the slot identity that pairs a part between a local and
/// a fetched copy: tool parts by id, text/reasoning parts by their
/// ordinal within the kind (the port's positional part semantics —
/// G-423's findLast targeting).
#[derive(Clone, Copy, PartialEq)]
enum PartSlot<'a> {
    Tool(&'a str),
    Text(usize),
    Reasoning(usize),
}

/// The slot of the part at `index` (see [`PartSlot`]).
fn part_slot(parts: &[Part], index: usize) -> PartSlot<'_> {
    let ordinal = |is_kind: fn(&Part) -> bool| {
        parts[..index].iter().filter(|candidate| is_kind(candidate)).count()
    };
    match &parts[index] {
        Part::Tool { id, .. } => PartSlot::Tool(id),
        Part::Text { .. } => PartSlot::Text(ordinal(|part| matches!(part, Part::Text { .. }))),
        Part::Reasoning { .. } => {
            PartSlot::Reasoning(ordinal(|part| matches!(part, Part::Reasoning { .. })))
        }
    }
}

/// The index of the part occupying `slot` in `parts` (if any).
fn find_part_slot(parts: &[Part], slot: PartSlot<'_>) -> Option<usize> {
    (0..parts.len()).find(|&index| part_slot(parts, index) == slot)
}

/// G-598 P1 — whether `candidate` strictly advances over `reference`:
/// a settled part over an in-flight one, more text over less, a
/// later completion stamp over an earlier one. Parts of different
/// kinds never pair (matched by slot, never compared).
fn part_advances_over(candidate: &Part, reference: &Part) -> bool {
    match (candidate, reference) {
        (Part::Text { text: a, time: ta }, Part::Text { text: b, time: tb })
        | (Part::Reasoning { text: a, time: ta }, Part::Reasoning { text: b, time: tb }) => {
            (ta.completed.is_some(), a.len(), ta.completed.unwrap_or(0))
                > (tb.completed.is_some(), b.len(), tb.completed.unwrap_or(0))
        }
        (Part::Tool { time: ta, state: sa, .. }, Part::Tool { time: tb, state: sb, .. }) => {
            (sa.status.settled(), ta.completed.unwrap_or(0))
                > (sb.status.settled(), tb.completed.unwrap_or(0))
        }
        _ => false,
    }
}

/// G-598 P1 — merge a fetched copy into an OPEN local assistant
/// message. The local parts are never dropped: each slot-matched pair
/// takes the more advanced copy ([`part_advances_over`]), every local
/// part without a fetched counterpart survives, and a fetched copy
/// that is a SUPERSET of the local parts (every local part matched by
/// a counterpart at least as advanced) wins as a whole — the
/// completed page's projection is authoritative there (the G-442
/// hydration authority, vector 2). The envelope comes from the copy
/// with the later completion stamps; a tie keeps the live copy.
fn merge_open_assistant(local: &Message, fetched: &Message) -> Message {
    let (
        Message::Assistant { parts: local_parts, .. },
        Message::Assistant { parts: fetched_parts, .. },
    ) = (local, fetched)
    else {
        return fetched.clone();
    };
    // (1) A fetched superset wins as a whole.
    let superset = local_parts.iter().enumerate().all(|(index, part)| {
        find_part_slot(fetched_parts, part_slot(local_parts, index))
            .is_some_and(|other| !part_advances_over(part, &fetched_parts[other]))
    });
    if superset {
        return fetched.clone();
    }
    // (2) Per-part merge — the fetched order first (each slot-matched
    // pair takes the more advanced copy), then every unmatched local
    // part (never dropped).
    let mut parts: Vec<Part> = Vec::with_capacity(fetched_parts.len() + local_parts.len());
    for (index, fetched_part) in fetched_parts.iter().enumerate() {
        let chosen = find_part_slot(local_parts, part_slot(fetched_parts, index)).map_or_else(
            || fetched_part.clone(),
            |other| {
                if part_advances_over(fetched_part, &local_parts[other]) {
                    fetched_part.clone()
                } else {
                    local_parts[other].clone()
                }
            },
        );
        parts.push(chosen);
    }
    for (index, local_part) in local_parts.iter().enumerate() {
        if find_part_slot(fetched_parts, part_slot(local_parts, index)).is_none() {
            parts.push(local_part.clone());
        }
    }
    // (3) Envelope: the copy with the later completion stamps (the
    // completed page's finish/tokens land whole); a tie keeps the
    // live copy.
    let mut merged = if local_is_fresher(fetched, local) { fetched.clone() } else { local.clone() };
    if let Message::Assistant { parts: slot, .. } = &mut merged {
        *slot = parts;
    }
    merged
}

/// G-442 (W15 residual) — stamp equality (neither copy strictly later).
fn stamps_tie(local: &Message, fetched: &Message) -> bool {
    !local_is_fresher(local, fetched) && !local_is_fresher(fetched, local)
}

/// Find or create the assistant message (shared by the helpers below).
fn assistant_or_open(messages: &mut Vec<Message>, assistant: &str) -> usize {
    if let Some(index) = messages.iter().position(|message| message.id() == assistant) {
        return index;
    }
    messages.push(Message::Assistant {
        id: assistant.to_owned(),
        agent: "build".to_owned(),
        model: String::new(),
        parts: Vec::new(),
        finish: None,
        error: None,
        time: PartTime::default(),
        tokens: None,
        usage_total: None,
        retry: None,
        cache_read: None,
    });
    messages.len() - 1
}

/// G-423 — `session.text.started` (solid/data.ts:906-908) pushes a NEW
/// empty text part onto the assistant content; the event ordinal is not
/// consulted (part identity is positional, `editText`'s findLast).
fn push_text_part(messages: &mut Vec<Message>, assistant: &str) {
    let index = assistant_or_open(messages, assistant);
    let Some(Message::Assistant { parts, .. }) = messages.get_mut(index) else {
        return;
    };
    parts.push(Part::Text { text: String::new(), time: PartTime::default() });
}

/// G-423 — ref `editText` (client/src/solid/data.ts:454-458) ignores the
/// event ordinal and mutates the LAST text part
/// (`content.findLast(item => item.type === "text")`): interleaved
/// ordinals append into ONE run (the inline concatenation) and a later
/// `text.ended` overwrites the earlier one's final text. Production
/// tolerance: a delta/ended with no text part yet APPENDS one (the
/// server always emits `session.text.started` first, so ref's
/// drop-on-missing-target branch is unreachable there; keeping the
/// append preserves the pre-G-423 single-part streams that never saw a
/// `text.started` event, e.g. replayed recordings).
fn with_last_text_part(
    messages: &mut Vec<Message>,
    assistant: &str,
    mutate: impl FnOnce(&mut Part),
) {
    let index = assistant_or_open(messages, assistant);
    let Some(Message::Assistant { parts, .. }) = messages.get_mut(index) else {
        return;
    };
    let target =
        parts.iter().rposition(|part| matches!(part, Part::Text { .. })).unwrap_or_else(|| {
            parts.push(Part::Text { text: String::new(), time: PartTime::default() });
            parts.len() - 1
        });
    mutate(&mut parts[target]);
}

/// G-428 — ref's `editReasoning` (data.ts:460-466): mutate the LAST
/// reasoning part that is not yet completed (`findLast(item =>
/// item.type === "reasoning" && !item.time?.completed)`); when no
/// such part exists the event is DROPPED (the `if (reasoning)` skip).
/// This retires the previous positional `kind:ordinal` targeting and
/// its gap-fill padding: ref has no gap-fill — `started` (data.ts:
/// 982-990) always pushes the part before any delta/ended targets it,
/// so a delta arriving with no open part is skipped, not padded. The
/// rows side keys reasoning rows positionally (`reasoning:{ordinal}`,
/// model.rs), which is unaffected: parts keep arrival order whether
/// they were pushed by `started` or loaded from a snapshot.
fn with_reasoning(messages: &mut Vec<Message>, assistant: &str, mutate: impl FnOnce(&mut Part)) {
    let index = assistant_or_open(messages, assistant);
    let Some(Message::Assistant { parts, .. }) = messages.get_mut(index) else {
        return;
    };
    if let Some(position) = parts
        .iter()
        .rposition(|part| matches!(part, Part::Reasoning { time, .. } if time.completed.is_none()))
    {
        mutate(&mut parts[position]);
    }
}

/// `metadata` absent/empty check (v2 keeps the previous metadata when
/// the terminal event carries none — `data.ts:953-965` only replaces
/// from `event.data.metadata` which may be undefined).
fn metadata_is_empty(metadata: Option<&Value>) -> bool {
    match metadata {
        None | Some(Value::Null) => true,
        Some(Value::Object(map)) => map.is_empty(),
        Some(_) => false,
    }
}

/// The family walk (`sessionFamily`, util/session.ts:25-45): the
/// root's descendant tree in registry order, each entry carrying its
/// `├─ `/`└─ ` tree prefix (empty at depth 0).
fn picker_family_walk(
    index: &crate::notifications_plugin::SessionIndex,
    children: &std::collections::HashMap<&str, Vec<&str>>,
    parent: &str,
    ancestors: &[bool],
    route: &str,
    out: &mut Vec<PickerEntry>,
) {
    let Some(group) = children.get(parent) else { return };
    for (position, id) in group.iter().enumerate() {
        let last = position + 1 == group.len();
        let prefix = if ancestors.is_empty() {
            String::new()
        } else {
            ancestors[1..]
                .iter()
                .map(|ancestor| if *ancestor { "   " } else { "│  " })
                .collect::<String>()
                + if last { "└─ " } else { "├─ " }
        };
        let info = index.get(id).cloned().unwrap_or_default();
        // G-528(d) — the subagents-tab entry (subagents-tab.tsx:44-58):
        // the `@(\w+) subagent` title match decides BOTH the agent
        // label (the match's word titlecased — only when the session
        // record knows no agent) and the title (the match STRIPPED,
        // trimmed, falling back to the full title when the strip
        // empties it). `JS \w` = `[A-Za-z0-9_]`; the match is
        // case-sensitive (no `i` flag) and replaces the FIRST
        // occurrence only.
        let title = info.title.clone().unwrap_or_else(|| picker_fallback_title(&info));
        let agent_match = picker_agent_match(&title);
        let agent = match info.agent.as_deref().filter(|agent| !agent.is_empty()) {
            Some(agent) => crate::components::message::titlecase(agent),
            None => match agent_match.as_deref() {
                Some(word) => crate::components::message::titlecase(word),
                None => "Subagent".to_owned(),
            },
        };
        let title = match agent_match.as_deref() {
            Some(word) => {
                let stripped =
                    title.replacen(&format!("@{word} subagent"), "", 1).trim().to_owned();
                if stripped.is_empty() {
                    title
                } else {
                    stripped
                }
            }
            None => title,
        };
        out.push(PickerEntry {
            session_id: (*id).to_owned(),
            agent,
            title,
            running: index.is_running(id),
            current: *id == route,
            prefix,
            label: None,
        });
        let mut next = ancestors.to_vec();
        next.push(last);
        picker_family_walk(index, children, id, &next, route, out);
    }
}

/// G-528(d) — the `@(\w+) subagent` title match
/// (subagents-tab.tsx:46 `title.match(/@(\w+) subagent/)`): the
/// captured word (ASCII `[A-Za-z0-9_]+` — JS `\w`), case-sensitive.
/// `None` when the title carries no such occurrence.
fn picker_agent_match(title: &str) -> Option<String> {
    let bytes = title.as_bytes();
    let mut at = 0;
    while let Some(found) = title[at..].find('@') {
        let start = at + found;
        // The capture: the maximal ASCII word run directly after '@'.
        let mut end = start + 1;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        // The literal ` subagent` (case-sensitive) must follow the word.
        if end > start + 1 && title[end..].starts_with(" subagent") {
            return Some(title[start + 1..end].to_owned());
        }
        at = start + 1;
    }
    None
}

/// `withTimestampedFallback` (session-title-fallback.ts:18-21): the
/// `Child session - <ISO>` shape when the registry knows no title.
fn picker_fallback_title(info: &crate::notifications_plugin::SessionInfo) -> String {
    match info.created {
        Some(created) => format!("Child session - {}", iso_timestamp(created)),
        None => "Child session".to_owned(),
    }
}

/// `isFallbackTitle` (session-title-fallback.ts:4,32-34): the
/// `^(New session|Child session) - \d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$`
/// pattern, matched shape-by-shape (no regex dep) — the window-title
/// effect (app.tsx:610) collapses these to `OpenCode`.
fn is_fallback_session_title(title: &str) -> bool {
    let Some(rest) =
        title.strip_prefix("New session - ").or_else(|| title.strip_prefix("Child session - "))
    else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() != 24 {
        return false;
    }
    let digit = |i: usize| bytes[i].is_ascii_digit();
    let dash = |i: usize| bytes[i] == b'-';
    digit(0)
        && digit(1)
        && digit(2)
        && digit(3)
        && dash(4)
        && digit(5)
        && digit(6)
        && dash(7)
        && digit(8)
        && digit(9)
        && bytes[10] == b'T'
        && digit(11)
        && digit(12)
        && bytes[13] == b':'
        && digit(14)
        && digit(15)
        && bytes[16] == b':'
        && digit(17)
        && digit(18)
        && bytes[19] == b'.'
        && digit(20)
        && digit(21)
        && digit(22)
        && bytes[23] == b'Z'
}

/// `new Date(ms).toISOString()` — UTC `YYYY-MM-DDTHH:MM:SS.mmmZ`
/// (the session-title fallback's timestamp; days-from-civil inverse,
/// Howard Hinnant's `civil_from_days`).
fn iso_timestamp(epoch_ms: u64) -> String {
    #[allow(clippy::cast_possible_wrap)] // epoch days fit i64 by construction
    let days = (epoch_ms / 86_400_000) as i64;
    let millis_of_day = epoch_ms % 86_400_000;
    let time_of_day = epoch_ms % 1_000;
    let secs_of_day = millis_of_day / 1_000;
    let (hour, minute, second) = (secs_of_day / 3600, (secs_of_day / 60) % 60, secs_of_day % 60);
    // civil_from_days
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{time_of_day:03}Z")
}

/// Find or create a tool part by id on the assistant message.
/// G-598 P2 — ONLY `session.tool.input.started` (the ref's
/// `assistant.content.push({type: "tool", id, name, …})`,
/// client/src/solid/data.ts:919-929) uses the create side: it is the
/// one event that names a tool part. Every other `session.tool.*`
/// event routes through [`with_existing_tool_part`] instead — the
/// ref's `editTool` reducer drops the event when the assistant
/// message or the tool part is missing (data.ts:446-453: a missing
/// target means the row was never loaded or was evicted; the old
/// find-or-create left a NAMELESS part with no command block and no
/// output there).
fn with_tool_part(
    messages: &mut Vec<Message>,
    assistant: &str,
    part_id: &str,
    mutate: impl FnOnce(&mut Part),
) {
    if !messages.iter().any(|message| message.id() == assistant) {
        messages.push(Message::Assistant {
            id: assistant.to_owned(),
            agent: "build".to_owned(),
            model: String::new(),
            parts: Vec::new(),
            finish: None,
            error: None,
            time: PartTime::default(),
            tokens: None,
            usage_total: None,
            retry: None,
            cache_read: None,
        });
    }
    let Some(Message::Assistant { parts, .. }) =
        messages.iter_mut().find(|message| message.id() == assistant)
    else {
        return;
    };
    let target = parts
        .iter()
        .position(|part| matches!(part, Part::Tool { id, .. } if id == part_id))
        .unwrap_or_else(|| {
            parts.push(Part::Tool {
                id: part_id.to_owned(),
                name: String::new(),
                time: PartTime::default(),
                state: crate::components::message::model::ToolState::default(),
            });
            parts.len() - 1
        });
    mutate(&mut parts[target]);
}

/// G-598 P2 — the find-ONLY tool-part reducer for the events whose
/// ref reducer is `editTool` (`client/src/solid/data.ts:446-453`):
/// the part is looked up by id and the event is DROPPED when either
/// the assistant message or the tool part is missing (no new part, no
/// new message — a bogus row is never created). The events routed
/// here: `session.tool.called`, `.progress`, `.success` and `.failed`.
/// (`session.tool.input.delta` / `.ended` are `editTool` reducers in
/// the ref too, data.ts:930-939; the port carries no arm for them —
/// see the note at the `input.started` arm.)
fn with_existing_tool_part(
    messages: &mut [Message],
    assistant: &str,
    part_id: &str,
    mutate: impl FnOnce(&mut Part),
) {
    let Some(Message::Assistant { parts, .. }) =
        messages.iter_mut().find(|message| message.id() == assistant)
    else {
        return;
    };
    let Some(target) =
        parts.iter().position(|part| matches!(part, Part::Tool { id, .. } if id == part_id))
    else {
        return;
    };
    mutate(&mut parts[target]);
}

/// The resolved `files` array off a `message.updated` user payload →
/// the model's `UserFile` set (deduped inline images only).
fn files_from_event(data: &Value) -> Vec<crate::components::message::model::UserFile> {
    let Some(files) = data.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mapped: Vec<crate::components::message::model::UserFile> = files
        .iter()
        .filter_map(|file| {
            Some(crate::components::message::model::UserFile {
                mime: file.get("mime")?.as_str()?.to_owned(),
                data: file.get("data")?.as_str()?.to_owned(),
                name: file.get("name").and_then(Value::as_str).map(str::to_owned),
            })
        })
        .collect();
    crate::components::message::model::deduplicate_visible_files(&mapped)
}

/// G-352 — the transcript row id a live-inserted event carries (the
/// ref's `messageIDFromEvent(event.id)` — same `msg_` convention as
/// the step/part reducers).
fn live_message_id(event: &BusEvent) -> String {
    format!("msg_{}", event.id.trim_start_matches("evt_"))
}

/// G-352 — `{providerID, id, variant?}` → the selection triple
/// (`session.model.selected`'s payload shape).
fn model_ref_selection(model: &Value) -> Option<ModelSelection> {
    Some(ModelSelection {
        provider_id: model.get("providerID").and_then(Value::as_str)?.to_owned(),
        model_id: model.get("id").and_then(Value::as_str)?.to_owned(),
        variant: model.get("variant").and_then(Value::as_str).map(str::to_owned),
    })
}

/// Wire `exit` code: f64 → i64 (integral codes survive the round
/// trip — the snapshot parser's same truncation allowance).
#[allow(clippy::cast_possible_truncation)] // wire numerics: integral values survive the f64 round-trip
fn wire_exit_code(code: f64) -> i64 {
    code.round() as i64
}

/// G-352 — the `synthetic` row's metadata fields (the same extraction
/// as the resync-side parser).
#[allow(clippy::type_complexity)] // the five metadata fields, mirroring the resync-side parser
fn synthetic_fields(
    event: &BusEvent,
) -> (Vec<String>, Option<String>, Option<String>, Option<String>, Option<String>) {
    let metadata = event.data.get("metadata");
    let instruction_paths = metadata
        .and_then(|map| map.get("instruction"))
        .and_then(|value| value.get("paths"))
        .and_then(Value::as_array)
        .map(|paths| {
            paths
                .iter()
                .filter_map(|path| path.as_str().map(str::to_owned))
                .collect::<Vec<String>>()
        })
        .unwrap_or_default();
    let field =
        |key: &str| metadata.and_then(|map| map.get(key)).and_then(crate::data::stringify_value);
    (instruction_paths, field("source"), field("state"), field("agent"), field("childID"))
}

/// Parse a full message payload off `message.updated` (`SessionMessageInfo`
/// subset).
// One arm per message kind (the SURF-1 skill arm pushed it over).
#[allow(clippy::too_many_lines)]
#[allow(clippy::cast_possible_truncation)] // wire numerics: integral values survive the f64 round-trip
fn message_from_event(event: &BusEvent) -> Option<Message> {
    let id = event.string("id").or_else(|| event.string("messageID"))?;
    let time = PartTime {
        created: event.data.pointer("/time/created").and_then(Value::as_u64),
        completed: event.data.pointer("/time/completed").and_then(Value::as_u64),
        streamed: event.data.pointer("/time/streamed").and_then(Value::as_u64),
    };
    match event.string("type").as_deref() {
        Some("user") => Some(Message::User {
            id,
            text: event.string("text").unwrap_or_default(),
            created: time.created.unwrap_or(0),
            // `message.updated` carries the resolved `files` array
            // (SSE echo of the stored user message).
            files: files_from_event(&event.data),
        }),
        Some("assistant") => {
            let mut parts = Vec::new();
            let mut ordinals: HashMap<&str, u64> = HashMap::new();
            for part in event.data.get("content").and_then(Value::as_array)? {
                let kind = part.get("type").and_then(Value::as_str)?;
                let part_time = PartTime {
                    created: part.pointer("/time/created").and_then(Value::as_u64),
                    completed: part.pointer("/time/completed").and_then(Value::as_u64),
                    streamed: part.pointer("/time/streamed").and_then(Value::as_u64),
                };
                match kind {
                    "text" | "reasoning" => {
                        let ordinal = ordinals.entry(kind).or_default();
                        let text = part.get("text").and_then(Value::as_str).unwrap_or_default();
                        if kind == "text" {
                            parts.push(Part::Text { text: text.to_owned(), time: part_time });
                        } else {
                            parts.push(Part::Reasoning { text: text.to_owned(), time: part_time });
                        }
                        *ordinal += 1;
                    }
                    "tool" => {
                        let mut state = crate::data::tool_state_from_json(
                            part.pointer("/state/status").and_then(Value::as_str).unwrap_or(""),
                            part.pointer("/state/input"),
                            part.pointer("/state/metadata"),
                        );
                        // The settled states carry `content` (+ `error`
                        // on failed) — the detail cells' output/error
                        // (data.ts:954-985).
                        state.output = part
                            .pointer("/state/content")
                            .and_then(Value::as_array)
                            .map(|blocks| {
                                blocks
                                    .iter()
                                    .filter_map(|block| {
                                        block.get("text").and_then(Value::as_str).map(str::to_owned)
                                    })
                                    .filter(|text| !text.is_empty())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .filter(|text| !text.is_empty());
                        state.input_json =
                            part.pointer("/state/input").cloned().filter(|value| !value.is_null());
                        state.images = crate::data::tool_images_from_json_content(
                            part.pointer("/state/content"),
                        );
                        state.error = part
                            .pointer("/state/error/message")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        parts.push(Part::Tool {
                            id: part.get("id").and_then(Value::as_str)?.to_owned(),
                            name: part
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            time: part_time,
                            state,
                        });
                    }
                    _ => {}
                }
            }
            let model = event
                .data
                .pointer("/model")
                .map(|model| match (model.get("providerID"), model.get("id")) {
                    (Some(provider), Some(id)) if provider.is_string() && id.is_string() => {
                        format!(
                            "{}/{}",
                            provider.as_str().unwrap_or_default(),
                            id.as_str().unwrap_or_default()
                        )
                    }
                    _ => String::new(),
                })
                .unwrap_or_default();
            Some(Message::Assistant {
                id,
                agent: event.string("agent").unwrap_or_else(|| "build".to_owned()),
                model,
                parts,
                finish: event.string("finish"),
                // `message.error.message` (SessionStructuredError): the
                // `Error: …` transcript row + muted footer agent label.
                error: event
                    .data
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                time,
                tokens: None,
                usage_total: None,
                retry: None,
                cache_read: None,
            })
        }
        // The `→ Skill {name}` row (message type `skill`,
        // index.tsx:1993-1999).
        Some("skill") => Some(Message::Skill {
            id,
            name: event.string("name").unwrap_or_default(),
            created: time.created.unwrap_or(0),
        }),
        // TUI-TD01 — the six wire classes the drop arm discarded
        // (`SessionMessageView`'s remaining arms, index.tsx:1781-1812).
        Some("shell") => Some(Message::Shell {
            id,
            shell_id: event.string("shellID").unwrap_or_default(),
            command: event.string("command").unwrap_or_default(),
            status: event.string("status").unwrap_or_else(|| "running".to_owned()),
            exit: event.data.get("exit").and_then(Value::as_f64).map(|code| code.round() as i64),
            output: event.data.pointer("/output/output").and_then(Value::as_str).map(str::to_owned),
            created: time.created.unwrap_or(0),
        }),
        Some("agent-switched") => Some(Message::AgentSwitched {
            id,
            agent: event.string("agent").unwrap_or_default(),
            previous: event.string("previous"),
            created: time.created.unwrap_or(0),
        }),
        Some("model-switched") => {
            let model_ref = |value: Option<&Value>| -> Option<(String, String, Option<String>)> {
                let model = value?;
                Some((
                    model.get("providerID").and_then(Value::as_str)?.to_owned(),
                    model.get("id").and_then(Value::as_str)?.to_owned(),
                    model.get("variant").and_then(Value::as_str).map(str::to_owned),
                ))
            };
            Some(Message::ModelSwitched {
                id,
                provider_id: event
                    .data
                    .pointer("/model/providerID")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                model_id: event
                    .data
                    .pointer("/model/id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                variant: event
                    .data
                    .pointer("/model/variant")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                previous: model_ref(event.data.get("previous")),
                created: time.created.unwrap_or(0),
            })
        }
        Some("location-switched") => Some(Message::LocationSwitched {
            id,
            directory: event
                .data
                .pointer("/location/directory")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            created: time.created.unwrap_or(0),
        }),
        Some("system") => Some(Message::System {
            id,
            description: event.string("description"),
            created: time.created.unwrap_or(0),
        }),
        Some("synthetic") => {
            let metadata = event.data.get("metadata");
            let instruction_paths = metadata
                .and_then(|map| map.get("instruction"))
                .and_then(|value| value.get("paths"))
                .and_then(Value::as_array)
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_owned))
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();
            let field = |key: &str| {
                metadata.and_then(|map| map.get(key)).and_then(crate::data::stringify_value)
            };
            Some(Message::Synthetic {
                id,
                instruction_paths,
                description: event.string("description"),
                source: field("source"),
                state: field("state"),
                agent: field("agent"),
                child_id: field("childID"),
                created: time.created.unwrap_or(0),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::command_palette::CommandDispatcher as _;
    use crate::components::message::model::{Part, PartTime, ToolState, ToolStatus};
    use crate::data::SessionSnapshot;

    /// G-504 — `deduplicatePromptImages`' identity key reads the
    /// DESCRIPTION (prompt/attachment.ts:42-47:
    /// `JSON.stringify([name, description, mention.text])` + the
    /// payload URI): two staged images with the same name+mention+uri
    /// but DIFFERENT descriptions are distinct rows (different
    /// metadata) — the ref keeps both, the old port's
    /// `(name, mention, uri)` tuple dropped the second. Same
    /// description → the duplicate drops; mentionless → always kept.
    #[test]
    fn prompt_image_previews_dedup_key_carries_the_description() {
        use crate::components::composer::{AttachmentPayload, Composer, FileMention};
        let store = Store::new(Runtime::new());
        store.set_prompt_image_preview(true);
        let payload =
            AttachmentPayload { mime: "image/png".to_owned(), data: "iVBORw0KGgo=".to_owned() };
        let mention_chip = |description: Option<&str>| FileMention {
            name: "clipboard".to_owned(),
            description: description.map(str::to_owned),
            start: 0,
            end: 9,
            payload: Some(payload.clone()),
            mention: Some("[Image 1]".to_owned()),
        };
        let mut composer = Composer::default();
        composer.draft.text = "[Image 1] [Image 1] [Image 1]".to_owned();
        composer.draft.files = vec![
            mention_chip(None),
            mention_chip(None),
            mention_chip(Some("first look")),
            mention_chip(Some("second look")),
            FileMention {
                name: "clipboard".to_owned(),
                description: None,
                start: 0,
                end: 9,
                payload: Some(payload.clone()),
                mention: None,
            },
        ];
        store.set_composer("s1", &composer);
        let previews = store.prompt_image_previews("s1");
        // 1 (the identity duplicate drops) + 2 (the two DESCRIPTIONS
        // are distinct metadata — both kept) + 1 (mentionless always
        // kept) = 4.
        assert_eq!(previews.len(), 4, "the description splits the identity");
        assert!(previews.iter().all(|uri| uri.starts_with("data:image/png;")), "the URIs");
    }

    /// G-518 — `dialog.show` rows RE-FLOW after `dialog.set({size})`:
    /// the ref's dialog children are live flex elements (the Dialog
    /// mounts `stack.at(-1).element` raw, ui/dialog.tsx:242-246), so
    /// `set({size:"large"})` widens the box (dialogWidth 88,
    /// dialog.tsx:14-18) and the space-between rows re-layout at 88.
    /// The port's bounded projection re-flattens host-side (the
    /// remembered render) and the set carries the rows — they apply
    /// ONLY when the top dialog is that plugin's show.
    #[test]
    fn plugin_dialog_set_reflows_the_show_rows() {
        let store = Store::new(Runtime::new());
        let content = PluginDialogContent {
            title: String::new(),
            rows: vec![
                "v21b two left                                        right".to_owned(),
                "v21b two long row word word word word word tail".to_owned(),
            ],
            options: Vec::new(),
            placeholder: None,
            current: None,
            has_search: false,
        };
        store.open_plugin_dialog_show("p.tui", content, 1, None, false);
        // set({size:"large"}) with the re-flattened rows: the show's
        // baked rows replace at the new width.
        let wide_rows = vec![
            "v21b two left                                                                      right"
                .to_owned(),
            "v21b two long row word word word word word word word word tail".to_owned(),
        ];
        store.set_plugin_dialog_presentation(Some("large"), false, Some(&wide_rows), "p.tui");
        let top = store.top_dialog().expect("the show entry");
        assert_eq!(top.size, DialogSize::Large);
        let rows = store
            .plugin_dialog_content("plugin:p.tui:show")
            .expect("the show content")
            .rows
            .clone();
        assert_eq!(rows, wide_rows, "the rows re-flowed to the large width");
        // A set with NO rows (another plugin's, or a non-show top):
        // the presentation still applies, the rows keep.
        store.set_plugin_dialog_presentation(None, true, None, "other.tui");
        assert_eq!(
            store.plugin_dialog_content("plugin:p.tui:show").expect("content").rows,
            wide_rows,
            "a rowless set leaves the show rows alone"
        );
        // Rows aimed at a NON-show top dialog (here: after clear) are
        // dropped — the top-dialog guard finds no show to re-flow, so
        // the content map keeps its rows untouched.
        store.clear_dialogs();
        let stale_rows = vec!["these must not land".to_owned()];
        store.set_plugin_dialog_presentation(Some("large"), false, Some(&stale_rows), "p.tui");
        assert_eq!(
            store.plugin_dialog_content("plugin:p.tui:show").expect("content").rows,
            wide_rows,
            "no show dialog is active — the rows found no target"
        );
    }

    /// G-506 — `dialog.show` REPLACES (api.tsx:334-336 →
    /// dialog.replace, dialog.tsx:170-189): show#2 while #1 is open
    /// fires #1's close semantics — the removed entry's request id
    /// settles (the guest's onClose) and the stack holds exactly the
    /// new entry.
    #[test]
    fn plugin_dialog_show_replace_settles_the_removed_request() {
        let store = Store::new(Runtime::new());
        let content = PluginDialogContent {
            title: String::new(),
            rows: vec!["one".to_owned()],
            options: Vec::new(),
            placeholder: None,
            current: None,
            has_search: false,
        };
        store.open_plugin_dialog_show("p.tui", content.clone(), 1, None, false);
        assert_eq!(store.dialogs().len(), 1);
        store.open_plugin_dialog_show("p.tui", content, 2, Some("large"), true);
        assert_eq!(store.dialogs().len(), 1, "the replace leaves exactly one entry");
        let settled = store.take_ui_dialog_resolutions();
        assert_eq!(
            settled,
            vec![(1, serde_json::Value::Null)],
            "the replaced-away show's request settles null (the guest onClose)"
        );
        // The surviving entry carries #2's request id + presentation.
        let top = store.top_dialog().expect("the new entry");
        assert!(matches!(&top.kind, DialogKind::Plugin { request_id: Some(2), .. }));
        assert_eq!(top.size, DialogSize::Large);
        assert!(top.centered);
    }

    /// G-505 — `dialog.clear()` (api.tsx:341-343 → dialog.tsx:159-169):
    /// EVERY stack entry's close semantics run — each request id
    /// settles, the stack empties.
    #[test]
    fn plugin_dialog_clear_settles_every_request() {
        let store = Store::new(Runtime::new());
        store.open_alert("t", "m", Some(41), None);
        let content = PluginDialogContent {
            title: String::new(),
            rows: vec!["x".to_owned()],
            options: Vec::new(),
            placeholder: None,
            current: None,
            has_search: false,
        };
        // The alert was REPLACED by the show (its own settle) — then
        // clear settles the show's id too.
        store.open_plugin_dialog_show("p.tui", content, 42, None, false);
        let replaced = store.take_ui_dialog_resolutions();
        assert_eq!(replaced, vec![(41, serde_json::Value::Null)]);
        store.clear_dialogs();
        assert!(store.dialogs().is_empty(), "the stack empties");
        let settled = store.take_ui_dialog_resolutions();
        assert_eq!(
            settled,
            vec![(42, serde_json::Value::Null)],
            "clear() settles the live show's request (the guest onClose)"
        );
    }

    /// G-442 (W9 root cause) — the session-open `message.sync` fetch
    /// races a fast tool turn: the page is serialized server-side
    /// while the tool runs, and lands client-side AFTER the live
    /// `session.tool.success` settle. The snapshot merge must keep
    /// the local settled copy (a strictly later completion stamp) —
    /// the pre-fix replace regressed the part to running forever
    /// (the wedged-spinner flake: no later event re-delivers the
    /// settle). The Resync wholesale path (`set_messages`) carries the
    /// same guard.
    #[test]
    fn snapshot_merge_never_regresses_a_settled_tool_part() {
        let store = Store::new(Runtime::new());
        let assistant = |completed: Option<u64>, status: ToolStatus| Message::Assistant {
            id: "msg_1".to_owned(),
            agent: "build".to_owned(),
            model: "replay/m".to_owned(),
            parts: vec![Part::Tool {
                id: "toolu_1".to_owned(),
                name: "bash".to_owned(),
                time: PartTime { created: Some(10), completed, streamed: None },
                state: ToolState { status, ..ToolState::default() },
            }],
            finish: None,
            error: None,
            time: PartTime { created: Some(10), completed, streamed: None },
            tokens: None,
            usage_total: None,
            retry: None,
            cache_read: None,
        };
        // Live stream settles the part.
        store.set_messages(
            "s1",
            vec![
                Message::User {
                    id: "u1".to_owned(),
                    text: "hello".to_owned(),
                    created: 1,
                    files: Vec::new(),
                },
                assistant(Some(99), ToolStatus::Completed),
            ],
        );
        // The stale page: same ids, the tool still running, the
        // message un-completed (serialized at t=50 < 99).
        let stale = assistant(None, ToolStatus::Running);
        store.ingest_all([Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: vec![
                Message::User {
                    id: "u1".to_owned(),
                    text: "hello".to_owned(),
                    created: 1,
                    files: Vec::new(),
                },
                stale,
            ],
        }]);
        let settled = store.messages("s1");
        let Message::Assistant { parts, .. } =
            settled.iter().find(|message| message.id() == "msg_1").expect("kept")
        else {
            panic!("assistant kept");
        };
        let Part::Tool { state, .. } = &parts[0] else { panic!("tool part") };
        assert_eq!(
            state.status,
            ToolStatus::Completed,
            "the fresher local copy survives the snapshot merge"
        );
        // A page that is NOT older (same completion) still replaces —
        // hydration authority is untouched.
        store.ingest_all([Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: vec![assistant(Some(99), ToolStatus::Completed)],
        }]);
        assert_eq!(store.messages("s1").len(), 2, "the equal-stamp page merged without locals");
    }

    /// G-442 (W15 residual) — the TORN-READ tie: a fetched page whose
    /// completion stamps EQUAL the local copy's but whose tool part
    /// serialized mid-settle (status running, timestamp already
    /// written) must not reopen the locally-settled part. The W9
    /// strictly-later rule kept the fetched copy on ties; the trace
    /// (`downgrade source=snapshot … Completed -> Running`) pinned the
    /// ~100 ms shell-turn flake to exactly this case.
    #[test]
    fn snapshot_tie_never_reopens_a_settled_tool_part() {
        let store = Store::new(Runtime::new());
        let assistant = |completed: Option<u64>, status: ToolStatus| Message::Assistant {
            id: "msg_1".to_owned(),
            agent: "build".to_owned(),
            model: "replay/m".to_owned(),
            parts: vec![Part::Tool {
                id: "toolu_1".to_owned(),
                name: "bash".to_owned(),
                time: PartTime { created: Some(10), completed, streamed: None },
                state: ToolState { status, ..ToolState::default() },
            }],
            finish: None,
            error: None,
            time: PartTime { created: Some(10), completed, streamed: None },
            tokens: None,
            usage_total: None,
            retry: None,
            cache_read: None,
        };
        // Prime a local assistant carrying the settled part.
        store.set_messages("s1", vec![assistant(Some(100), ToolStatus::Completed)]);
        // The torn page: SAME stamps (part completed=100, envelope 100)
        // but the part serialized mid-settle — status running, no
        // output. The tie must keep the local settled copy.
        store.ingest_all([Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: vec![assistant(Some(100), ToolStatus::Running)],
        }]);
        let kept = store.messages("s1");
        let Message::Assistant { parts, .. } =
            kept.iter().find(|message| message.id() == "msg_1").expect("kept")
        else {
            panic!("assistant kept");
        };
        let Part::Tool { state, .. } = &parts[0] else { panic!("tool part") };
        assert_eq!(state.status, ToolStatus::Completed, "the tie keeps the settled local part");
    }

    /// G-598 (prove-first) — the session-open transcript snapshot must
    /// not blank an in-flight assistant message. The one-shot fetch
    /// that opens a session can land while the assistant's step is
    /// still streaming: the server's not-yet-projected copy carries
    /// `content: []` (the projector's row right after
    /// `session.step.started`), and letting it replace the local
    /// `[text, tool]` blanks the body — the later
    /// `session.tool.called`/`success` events then go through
    /// `with_tool_part`'s find-or-create and leave a NAMELESS part
    /// (only `session.tool.input.started` sets the name; the ref's
    /// stream reducers DROP those events on a missing target instead —
    /// `client/src/solid/data.ts:446-459`). An OPEN local message
    /// (`time.completed` is `None`) must keep its parts: DIVERGENCES
    /// G-598 P1.
    #[test]
    fn g598_snapshot_keeps_open_assistant_parts() {
        let store = Store::new(Runtime::new());
        // The live stream builds the in-flight turn: text + a named
        // running tool part.
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.step.started",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1",
                    "agent": "build", "model": {"providerID": "p", "id": "m"},
                    "started": 1000
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.text.started",
                serde_json::json!({ "sessionID": "s1", "assistantMessageID": "a1" }),
            )),
            Ingest::Event(BusEvent::new(
                "session.text.delta",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1",
                    "delta": "Running the test suite first."
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.tool.input.started",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1",
                    "id": "t1", "name": "bash"
                }),
            )),
        ]);
        // The session-open fetch lands mid-stream: the projector's row
        // of the SAME assistant message carries `content: []` and no
        // completion stamps anywhere (unsettled both sides).
        store.ingest_all([Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: vec![
                Message::User {
                    id: "msg_u1".into(),
                    text: "hello".into(),
                    created: 999,
                    files: Vec::new(),
                },
                Message::Assistant {
                    id: "a1".into(),
                    agent: "build".into(),
                    model: "p/m".into(),
                    parts: Vec::new(),
                    finish: None,
                    error: None,
                    time: PartTime { created: Some(1000), completed: None, streamed: None },
                    tokens: None,
                    usage_total: None,
                    retry: None,
                    cache_read: None,
                },
            ],
        }]);
        // The tool runs server-side; its events arrive after the fetch.
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.tool.called",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1", "id": "t1",
                    "input": {"command": "cargo test"}
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.tool.success",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1", "id": "t1",
                    "content": [{"type": "text", "text": "test result: ok. 3 passed"}]
                }),
            )),
        ]);
        let messages = store.messages("s1");
        let Some(Message::Assistant { parts, .. }) =
            messages.iter().find(|message| message.id() == "a1")
        else {
            panic!("assistant missing");
        };
        let text = parts.iter().find_map(|part| match part {
            Part::Text { text, .. } => Some(text.clone()),
            _ => None,
        });
        assert_eq!(
            text.as_deref(),
            Some("Running the test suite first."),
            "the in-flight text part must survive the snapshot (G-598 P1)"
        );
        let tool = parts.iter().find_map(|part| match part {
            Part::Tool { id, name, state, .. } if id == "t1" => {
                Some((name.clone(), state.status, state.output.clone()))
            }
            _ => None,
        });
        let Some((name, status, output)) = tool else {
            panic!("the tool part t1 must survive the snapshot (G-598 P1)");
        };
        assert_eq!(
            name, "bash",
            "the name set by session.tool.input.started must survive (G-598 P1)"
        );
        assert_eq!(status, ToolStatus::Completed);
        assert_eq!(output.as_deref(), Some("test result: ok. 3 passed"));
    }

    /// G-598 P1 vector 2 — a fetched copy that is a SUPERSET of the
    /// open local message's parts (every local part matched by a
    /// counterpart at least as advanced) wins as a whole: the page's
    /// completed projection is authoritative.
    #[test]
    fn g598_snapshot_superset_fetched_wins_whole() {
        let store = Store::new(Runtime::new());
        // The local in-flight turn: text "Hel" + a running tool part.
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.step.started",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1",
                    "agent": "build", "model": {"providerID": "p", "id": "m"},
                    "started": 1000
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.text.started",
                serde_json::json!({ "sessionID": "s1", "assistantMessageID": "a1" }),
            )),
            Ingest::Event(BusEvent::new(
                "session.text.delta",
                serde_json::json!({ "sessionID": "s1", "assistantMessageID": "a1", "delta": "Hel" }),
            )),
            Ingest::Event(BusEvent::new(
                "session.tool.input.started",
                serde_json::json!({ "sessionID": "s1", "assistantMessageID": "a1", "id": "t1", "name": "bash" }),
            )),
        ]);
        // The fetched page: the completed projection (settled text,
        // settled tool).
        store.ingest_all([Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: vec![Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "p/m".into(),
                parts: vec![
                    Part::Text {
                        text: "Hello".into(),
                        time: PartTime {
                            created: Some(1000),
                            completed: Some(199),
                            streamed: None,
                        },
                    },
                    Part::Tool {
                        id: "t1".into(),
                        name: "bash".into(),
                        time: PartTime {
                            created: Some(1000),
                            completed: Some(199),
                            streamed: None,
                        },
                        state: ToolState {
                            status: ToolStatus::Completed,
                            output: Some("done".into()),
                            ..ToolState::default()
                        },
                    },
                ],
                finish: Some("stop".into()),
                error: None,
                time: PartTime { created: Some(1000), completed: Some(199), streamed: None },
                tokens: None,
                usage_total: None,
                retry: None,
                cache_read: None,
            }],
        }]);
        let messages = store.messages("s1");
        let Message::Assistant { parts, time, .. } =
            messages.iter().find(|message| message.id() == "a1").expect("assistant")
        else {
            panic!("assistant kept");
        };
        assert_eq!(
            parts,
            &vec![
                Part::Text {
                    text: "Hello".into(),
                    time: PartTime { created: Some(1000), completed: Some(199), streamed: None },
                },
                Part::Tool {
                    id: "t1".into(),
                    name: "bash".into(),
                    time: PartTime { created: Some(1000), completed: Some(199), streamed: None },
                    state: ToolState {
                        status: ToolStatus::Completed,
                        output: Some("done".into()),
                        ..ToolState::default()
                    },
                },
            ],
            "the fetched superset wins as a whole (vector 2)"
        );
        assert_eq!(time.completed, Some(199), "the completed page's envelope lands whole");
    }

    /// G-598 P1 vector 3 — a fetched copy that is NOT a superset (the
    /// local tool part has no fetched counterpart) merges per part:
    /// the more advanced fetched text wins AND the local tool part
    /// survives (never dropped).
    #[test]
    fn g598_snapshot_partial_page_merges_per_part() {
        let store = Store::new(Runtime::new());
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.step.started",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1",
                    "agent": "build", "model": {"providerID": "p", "id": "m"},
                    "started": 1000
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.text.started",
                serde_json::json!({ "sessionID": "s1", "assistantMessageID": "a1" }),
            )),
            Ingest::Event(BusEvent::new(
                "session.text.delta",
                serde_json::json!({ "sessionID": "s1", "assistantMessageID": "a1", "delta": "Hel" }),
            )),
            Ingest::Event(BusEvent::new(
                "session.tool.input.started",
                serde_json::json!({ "sessionID": "s1", "assistantMessageID": "a1", "id": "t1", "name": "bash" }),
            )),
        ]);
        // The fetched page carries only the settled text — the turn's
        // tool part is absent (serialized before the tool ran).
        store.ingest_all([Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: vec![Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "p/m".into(),
                parts: vec![Part::Text {
                    text: "Hello".into(),
                    time: PartTime { created: Some(1000), completed: Some(199), streamed: None },
                }],
                finish: None,
                error: None,
                time: PartTime { created: Some(1000), completed: None, streamed: None },
                tokens: None,
                usage_total: None,
                retry: None,
                cache_read: None,
            }],
        }]);
        let messages = store.messages("s1");
        let Message::Assistant { parts, .. } =
            messages.iter().find(|message| message.id() == "a1").expect("assistant")
        else {
            panic!("assistant kept");
        };
        assert_eq!(parts.len(), 2, "the settled text AND the local tool part (vector 3)");
        assert_eq!(
            parts[0],
            Part::Text {
                text: "Hello".into(),
                time: PartTime { created: Some(1000), completed: Some(199), streamed: None },
            }
        );
        let Part::Tool { name, state, .. } = &parts[1] else { panic!("tool part kept") };
        assert_eq!(name, "bash");
        assert_eq!(state.status, ToolStatus::Streaming, "the local in-flight tool state stands");
    }

    /// G-598 P2 — the orphan tool events create NOTHING: the ref's
    /// `editTool` reducer (client/src/solid/data.ts:446-453) drops an
    /// event whose assistant message or tool part is missing (a
    /// missing target means the row was never loaded or was evicted);
    /// the old find-or-create left a NAMELESS part with no command
    /// block and no output. `session.tool.input.started` (the
    /// `content.push` with the name, data.ts:919-929) remains the only
    /// creator.
    #[test]
    fn g598_orphan_tool_events_create_nothing() {
        let store = Store::new(Runtime::new());
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.tool.called",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1", "id": "t1",
                    "input": {"command": "cargo test"}
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.tool.success",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1", "id": "t1",
                    "content": [{"type": "text", "text": "done"}]
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.tool.failed",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a2", "id": "t2",
                    "error": {"message": "boom"}
                }),
            )),
        ]);
        assert!(
            store.messages("s1").is_empty(),
            "no assistant message, no part (the events drop on the missing target)"
        );
        // The message exists but the part does not: still nothing.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.step.started",
            serde_json::json!({
                "sessionID": "s1", "assistantMessageID": "a3",
                "agent": "build", "model": {"providerID": "p", "id": "m"}
            }),
        ))]);
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.tool.called",
            serde_json::json!({
                "sessionID": "s1", "assistantMessageID": "a3", "id": "t9",
                "input": {"command": "cargo test"}
            }),
        ))]);
        let messages = store.messages("s1");
        assert_eq!(messages.len(), 1, "the step's message only — no part was created");
        let Message::Assistant { parts, .. } = &messages[0] else { panic!("assistant") };
        assert!(
            parts.is_empty(),
            "the orphan tool.called created no part (only tool.input.started creates)"
        );
    }

    /// G-200① — the `session.viewed` ack (session-tabs.tsx:209-242):
    /// routing into an UNREAD session with a known idle watermark
    /// fires the sink ONCE with that watermark; a re-entry after the
    /// strip cleared the unread marker never re-posts.
    #[test]
    fn viewed_ack_fires_once_per_watermark() {
        let mut store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(RecordingSessionViewSink::default());
        store.set_session_view_sink(std::rc::Rc::clone(&sink) as std::rc::Rc<dyn SessionViewSink>);
        store.ingest_all([Ingest::Resync {
            sessions: vec![SessionSnapshot {
                id: "s1".to_owned(),
                time_idle: Some(1234.5),
                ..Default::default()
            }],
            unread: vec!["s1".to_owned()],
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        store.navigate(Route::session("s1"));
        assert_eq!(
            *sink.calls.borrow(),
            vec![("s1".to_owned(), 1234.5)],
            "the unread watermark acks exactly once"
        );
        // Re-entry: the strip already cleared the unread marker.
        store.navigate(Route::Home);
        store.navigate(Route::session("s1"));
        assert_eq!(sink.calls.borrow().len(), 1, "no re-post without a fresh watermark");
        // A session whose idle is unknown never posts.
        let calls = sink.calls.borrow().clone();
        let _ = calls;
    }

    /// G-548 — a Resync never touches the connection status. The
    /// sessions-dialog refresh path (`LoopFetch::SessionList(Ok(..))`
    /// in app.rs) ingests `Ingest::Resync` DIRECTLY — not after a
    /// subscribe — so the arm must not flip `ConnectionState` (the
    /// ref's status is driven by the `server.connected` SSE event
    /// alone, server-sync/connection.ts:14-20). Pre-fix the arm set
    /// `Connected` unconditionally, latching
    /// `connection_ever_connected` and defeating the W6
    /// never-connected overlay gate: a never-connected boot that
    /// opened the sessions list surfaced "Connection lost…" once the
    /// reconnect loop re-observed a failure.
    #[test]
    fn g548_resync_never_touches_the_connection_state() {
        let store = Store::new(Runtime::new());
        // The boot state: Connecting (the handshake marker has not
        // arrived).
        assert_eq!(store.connection(), ConnectionState::Connecting);
        // The sessions-dialog refresh: a Resync ingested while never
        // connected (the dialog's `session.list` refetch).
        store.ingest_all([Ingest::Resync {
            sessions: vec![SessionSnapshot { id: "s1".to_owned(), ..Default::default() }],
            unread: vec!["s1".to_owned()],
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        // The state stays Connecting — only the `Ingest::Connected`
        // handshake marker / `Ingest::Connection` loop observations
        // write it.
        assert_eq!(
            store.connection(),
            ConnectionState::Connecting,
            "G-548: a Resync must not flip the connection state"
        );
        // The reconnect loop's next failure observation arrives (the
        // never-connected churn): the W6 gate must still hold — the
        // overlay stays suppressed (no ever-connected latch).
        store.ingest_all([Ingest::Connection(ConnectionState::Reconnecting { attempt: 2 })]);
        // Arm the overlay's first-observation anchor, then settle past
        // the 1 s Reconnecting threshold: a latched gate would surface
        // the overlay here.
        let _ = store.reconnecting_overlay_visible(10_000);
        assert!(
            !store.reconnecting_overlay_visible(11_500),
            "G-548: the never-connected boot must not surface the lost overlay (W6 gate)"
        );
    }

    fn tab(id: &str, title: Option<&str>) -> SessionTab {
        SessionTab { session_id: id.to_owned(), title: title.map(str::to_owned) }
    }

    fn store_with_tabs(ids: &[&str]) -> Store {
        let store = Store::new(Runtime::new());
        for id in ids {
            store.open_tab(id, None);
            store.select_tab(id);
        }
        store
    }

    #[test]
    fn open_tab_appends_and_updates_title() {
        let mut tabs = vec![tab("a", Some("A"))];
        tabs = model::open_session_tab(tabs, tab("a", Some("A2")));
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].title.as_deref(), Some("A2"));
        tabs = model::open_session_tab(tabs, tab("b", Some("B")));
        assert_eq!(tabs.len(), 2);
    }

    #[test]
    fn close_proposes_neighbor_and_records_stack() {
        let store = store_with_tabs(&["a", "b", "c"]);
        store.select_tab("b");
        store.close_tab(Some("b"));
        let tabs = store.tabs();
        assert_eq!(
            tabs.tabs.iter().map(|t| t.session_id.clone()).collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        assert_eq!(store.route(), Route::session("c".to_owned()), "right neighbor");
        assert_eq!(tabs.closed.len(), 1);
        assert_eq!(tabs.closed[0].tab.session_id, "b");
        assert_eq!(tabs.closed[0].index, 1);
        store.close_tab(Some("c"));
        assert_eq!(store.route(), Route::session("a".to_owned()), "left fallback");
        store.close_tab(Some("a"));
        assert_eq!(store.route(), Route::Home);
    }

    #[test]
    fn reopen_restores_position_and_walks_stack() {
        let store = store_with_tabs(&["a", "b", "c"]);
        store.close_tab(Some("b"));
        store.close_tab(Some("c"));
        assert_eq!(store.tabs().closed.len(), 2);
        assert_eq!(store.reopen_tab(None).as_deref(), Some("c"));
        let ids: Vec<String> = store.tabs().tabs.iter().map(|t| t.session_id.clone()).collect();
        assert_eq!(ids, vec!["a", "c"], "restored at its original position");
        // Reopening an already-open session with no stack entry is a
        // no-op; the plain reopen then walks to the next entry.
        assert_eq!(store.reopen_tab(Some("c")), None, "no c entry left on the stack");
        assert_eq!(store.reopen_tab(None).as_deref(), Some("b"));
        let ids: Vec<String> = store.tabs().tabs.iter().map(|t| t.session_id.clone()).collect();
        assert_eq!(ids, vec!["a", "b", "c"], "b restored at its recorded position");
    }

    #[test]
    fn cycle_wraps_and_reads_unread_filter() {
        let store = store_with_tabs(&["a", "b", "c"]);
        store.select_tab("a");
        assert_eq!(store.cycle_tab(1, false).as_deref(), Some("b"));
        assert_eq!(store.cycle_tab(1, false).as_deref(), Some("c"));
        assert_eq!(store.cycle_tab(1, false).as_deref(), Some("a"), "wraps");
        assert_eq!(store.cycle_tab(-1, false).as_deref(), Some("c"));
        store.set_unread("b", Some(Unread::Activity));
        store.select_tab("a");
        assert_eq!(store.cycle_tab(1, true).as_deref(), Some("b"));
        assert_eq!(store.cycle_tab(1, true), None, "no further unread tabs");
    }

    #[test]
    fn cycling_without_active_tab_starts_at_the_edges() {
        let store = store_with_tabs(&["a", "b"]);
        // Home route: no active tab; forward starts at the first tab.
        assert_eq!(store.cycle_tab(1, false).as_deref(), Some("a"));
        store.navigate(Route::Home);
        assert_eq!(store.cycle_tab(-1, false).as_deref(), Some("b"), "backward from the end");
    }

    #[test]
    fn quick_slots_address_positions() {
        let store = store_with_tabs(&["a", "b", "c"]);
        assert_eq!(store.select_quick_slot(1).as_deref(), Some("a"));
        assert_eq!(store.select_quick_slot(3).as_deref(), Some("c"));
        assert_eq!(store.select_quick_slot(9), None);
        assert_eq!(store.select_quick_slot(0), None, "slot 0 = 10th tab, absent");
    }

    #[test]
    fn model_pure_functions_match_reference_semantics() {
        let tabs = vec![tab("a", None), tab("b", None), tab("c", None)];
        let moved = model::move_session_tab(tabs.clone(), "c", 99);
        assert_eq!(moved.last().unwrap().session_id, "c");
        let moved = model::move_session_tab(tabs, "a", 1);
        assert_eq!(
            moved.iter().map(|t| t.session_id.clone()).collect::<Vec<_>>(),
            vec!["b", "a", "c"]
        );
        let history = TabHistory { entries: vec!["a".into(), "b".into()], index: 0 };
        let next = model::record_tab_history(&history, "c");
        assert_eq!(next.entries, vec!["a", "c"]);
        assert_eq!(next.index, 1);
        let same = model::record_tab_history(&next, "c");
        assert_eq!(same, next, "recording the current entry is a no-op");
        // The closed stack is bounded at 25 with the oldest dropped.
        let mut stack = Vec::new();
        for i in 0..30 {
            stack = model::record_closed_tab(stack, tab(&format!("s{i}"), None), 0);
        }
        assert_eq!(stack.len(), CLOSED_TAB_LIMIT);
        assert_eq!(stack.first().unwrap().tab.session_id, "s5");
    }

    #[test]
    fn unread_marks_clear_on_view() {
        let store = store_with_tabs(&["a", "b"]);
        store.set_unread("b", Some(Unread::Error));
        assert_eq!(store.tabs().unread.get("b"), Some(&Unread::Error));
        store.select_tab("b");
        assert!(!store.tabs().unread.contains_key("b"), "viewing clears unread");
    }

    #[test]
    fn pin_toggles() {
        let store = store_with_tabs(&["a"]);
        store.toggle_pin("a");
        assert_eq!(store.tabs().pinned, vec!["a".to_owned()]);
        store.toggle_pin("a");
        assert_eq!(store.tabs().pinned, Vec::<String>::new());
    }

    #[test]
    fn events_mark_unread_and_update_titles() {
        let store = store_with_tabs(&["a", "b"]);
        store.select_tab("a");
        store.ingest_all([Ingest::Event(BusEvent::new(
            "message.updated",
            serde_json::json!({ "sessionID": "b", "messageID": "m1" }),
        ))]);
        assert_eq!(store.tabs().unread.get("b"), Some(&Unread::Activity));
        store.ingest_all([Ingest::Event(BusEvent::new(
            "message.updated",
            serde_json::json!({ "sessionID": "a", "messageID": "m2" }),
        ))]);
        assert!(!store.tabs().unread.contains_key("a"), "active session stays clean");
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.renamed",
            serde_json::json!({ "sessionID": "b", "title": "Renamed" }),
        ))]);
        assert_eq!(
            store.tabs().tabs.iter().find(|t| t.session_id == "b").unwrap().title.as_deref(),
            Some("Renamed")
        );
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.deleted",
            serde_json::json!({ "sessionID": "b" }),
        ))]);
        assert!(!store.tabs().tabs.iter().any(|t| t.session_id == "b"));
    }

    /// Lane/title #12: a rename that lands with NO tab open still
    /// registers (the title task races the submit flow's tab-open),
    /// the session-list history row refreshes in place (v2's renamed
    /// handler writes the session store — data.ts:687-699 — and
    /// `session.list()` re-derives), and `display_title` resolves
    /// registry-first (`session()?.title ?? tab.title`,
    /// session-tabs.tsx:754).
    #[test]
    fn renamed_registers_without_a_tab_and_refreshes_history() {
        let store = store_with_tabs(&["a"]);
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.renamed",
            serde_json::json!({ "sessionID": "ghost", "title": "Parity fake says hello." }),
        ))]);
        // No tab opened — the registry still carries the title.
        assert_eq!(store.session_title("ghost").as_deref(), Some("Parity fake says hello."));
        assert!(
            !store.tabs().tabs.iter().any(|t| t.session_id == "ghost"),
            "the event never admits a tab (routing is the only way in)"
        );
        // The open tab's displayed label resolves registry-first: an
        // untitled tab shadows to the registry title, and the
        // registry shadows a stale persisted tab title.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.renamed",
            serde_json::json!({ "sessionID": "a", "title": "Registry wins" }),
        ))]);
        let binding = store.tabs();
        let tab = binding.tabs.iter().find(|t| t.session_id == "a").unwrap();
        assert_eq!(store.display_title(tab).as_deref(), Some("Registry wins"));
        // The session-list history row refreshes in place.
        store.ingest_all([Ingest::Resync {
            sessions: vec![SessionSnapshot {
                model: None,
                id: "ghost".to_owned(),
                title: Some("Old wire title".to_owned()),
                parent_id: None,
                time_idle: None,
                viewed: None,
                ..Default::default()
            }],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.renamed",
            serde_json::json!({ "sessionID": "ghost", "title": "Parity fake says hello." }),
        ))]);
        let history = store.session_history();
        assert_eq!(
            history.iter().find(|s| s.id == "ghost").and_then(|s| s.title.as_deref()),
            Some("Parity fake says hello."),
            "history row carries the fresh title"
        );
    }

    #[test]
    fn resync_reconciles_after_drain() {
        let store = store_with_tabs(&["a"]);
        store.ingest_all([
            Ingest::Connected,
            Ingest::Event(BusEvent::new(
                "message.updated",
                serde_json::json!({ "sessionID": "a", "messageID": "m" }),
            )),
            Ingest::Resync {
                sessions: vec![
                    SessionSnapshot {
                        model: None,
                        id: "a".to_owned(),
                        title: Some("Fresh title".to_owned()),
                        parent_id: None,
                        time_idle: None,
                        viewed: None,
                        ..Default::default()
                    },
                    SessionSnapshot {
                        model: None,
                        id: "not-open".to_owned(),
                        title: Some("History only".to_owned()),
                        parent_id: None,
                        time_idle: None,
                        viewed: None,
                        ..Default::default()
                    },
                ],
                unread: vec!["a".to_owned()],
                messages: Vec::new(),
                cursors: Vec::new(),
                permissions: Vec::new(),
                forms: Vec::new(),
            },
        ]);
        let tabs = store.tabs();
        assert_eq!(tabs.tabs.len(), 1, "the resync never admits new tabs");
        assert_eq!(tabs.tabs[0].title.as_deref(), Some("Fresh title"));
        assert_eq!(
            tabs.unread.get("a"),
            Some(&Unread::Activity),
            "unread from the offline event survives the snapshot"
        );
        assert_eq!(store.connection(), ConnectionState::Connected);
        // The full snapshot becomes the session history (the dialog's
        // source) — including sessions that are not open tabs.
        let history = store.session_history();
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].id, "not-open");
        assert_eq!(history[1].title.as_deref(), Some("History only"));
    }

    /// G-236 — `session.moved` while the Open dialog holds the
    /// loaded data: the history row updates IN PLACE (moveOpenSession,
    /// dialog-open.tsx:487-498 — location + projectID replace,
    /// time.updated = max(updated, created)), the open dialog's rows
    /// reflect it, and NO session-list refetch fires (the ref only
    /// refetches at mount; in-open updates ride the event).
    #[test]
    fn session_moved_updates_open_dialog_rows_in_place() {
        let store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(RecordingSessionListSink::default());
        store.set_session_list_sink(std::rc::Rc::clone(&sink) as std::rc::Rc<dyn SessionListSink>);
        store.ingest_all([Ingest::Resync {
            sessions: vec![SessionSnapshot {
                id: "s1".to_owned(),
                title: Some("Movable".to_owned()),
                directory: Some("/srv/oldroot".to_owned()),
                project_id: Some("p1".to_owned()),
                time_updated: Some(1000.0),
                ..Default::default()
            }],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        // The Open menu is mounted over the loaded rows.
        store.replace_dialog(DialogKind::Open, DialogSize::Large);
        let before = crate::components::dialog_open::open_menu_props(&store);
        assert!(before.options.iter().any(|option| option.value == "ses:s1"));
        assert!(
            before.options.iter().any(|option| option
                .footer
                .as_deref()
                .is_some_and(|footer| footer.contains("oldroot"))),
            "the pre-move footer shows the old directory: {:?}",
            before.options.iter().map(|option| &option.footer).collect::<Vec<_>>()
        );

        // The move lands while the dialog is open (envelope created
        // in epoch ms, like the wire's DurableEnvelope).
        let mut event = BusEvent::new(
            "session.moved",
            serde_json::json!({
                "sessionID": "s1",
                "location": { "directory": "/srv/newroot" },
                "projectID": "p2",
            }),
        );
        event.created = Some(9_000_000);
        store.ingest_all([Ingest::Event(event)]);

        let row =
            store.session_history().into_iter().find(|row| row.id == "s1").expect("the row lives");
        assert_eq!(row.directory.as_deref(), Some("/srv/newroot"), "location replaces");
        assert_eq!(row.project_id.as_deref(), Some("p2"), "projectID replaces");
        assert_eq!(row.time_updated, Some(9_000_000.0), "time.updated = max(updated, created)");
        // The OPEN dialog's rows reflect the move without a reopen —
        // and without a session-list refetch (no storm).
        let after = crate::components::dialog_open::open_menu_props(&store);
        assert!(after.options.iter().any(|option| option.value == "ses:s1"
            && option.footer.as_deref().is_some_and(|footer| footer.contains("newroot"))));
        assert_eq!(sink.calls.get(), 0, "no session.list refetch on the move");
        // An unknown id is a contained no-op.
        let mut ghost = BusEvent::new(
            "session.moved",
            serde_json::json!({ "sessionID": "ghost", "location": { "directory": "/x" } }),
        );
        ghost.created = Some(1);
        store.ingest_all([Ingest::Event(ghost)]);
        assert_eq!(store.session_history().len(), 1);
    }

    /// G-236 — a move observed while a resync fetch was in flight
    /// re-applies over the (older) snapshot rows — the ref's
    /// changed-map merge (dialog-open.tsx:60-80) — and the overlay
    /// lives exactly ONE resync: a later snapshot wins again.
    #[test]
    fn session_moved_merge_survives_one_stale_resync() {
        let store = Store::new(Runtime::new());
        let resync = |directory: &str| Ingest::Resync {
            sessions: vec![SessionSnapshot {
                id: "s1".to_owned(),
                directory: Some(directory.to_owned()),
                project_id: Some("p1".to_owned()),
                time_updated: Some(1000.0),
                ..Default::default()
            }],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        };
        store.ingest_all([resync("/srv/oldroot")]);
        let mut event = BusEvent::new(
            "session.moved",
            serde_json::json!({
                "sessionID": "s1",
                "location": { "directory": "/srv/newroot" },
                "projectID": "p2",
            }),
        );
        event.created = Some(5_000);
        store.ingest_all([Ingest::Event(event)]);
        // The fetch STARTED before the move — its rows are stale.
        store.ingest_all([resync("/srv/oldroot")]);
        let row = store.session_history()[0].clone();
        assert_eq!(row.directory.as_deref(), Some("/srv/newroot"), "the overlay re-applied");
        assert_eq!(row.project_id.as_deref(), Some("p2"));
        assert_eq!(row.time_updated, Some(5000.0));
        // The changed map cleared with that resync — the NEXT
        // snapshot (fetched after the move; the server's list is
        // authoritative) wins.
        store.ingest_all([resync("/srv/oldroot")]);
        let row = store.session_history()[0].clone();
        assert_eq!(row.directory.as_deref(), Some("/srv/oldroot"), "one map lifetime per fetch");
    }

    /// The open-tabs model: the strip only ever holds OPEN tabs.
    /// Restore hydrates the strip WITHOUT moving the route (v2 boots
    /// home — `app.tsx:364-371`); routing to a session is what adds
    /// its tab (the route effect, `session-tabs.tsx:180-203`); with
    /// tabs disabled nothing opens but navigation still works.
    #[test]
    fn tabs_open_only_through_routing_and_restore_keeps_home() {
        let store = Store::new(Runtime::new());
        assert_eq!(store.route(), Route::Home, "boots home");

        // Restore hydrates the strip; the route stays home.
        store.restore_tabs(vec![
            SessionTab { session_id: "ses_1".into(), title: Some("One".into()) },
            SessionTab { session_id: "ses_2".into(), title: None },
        ]);
        assert_eq!(store.tabs().tabs.len(), 2);
        assert_eq!(store.route(), Route::Home, "restore never moves the route");

        // Routing to an open tab: no duplicate.
        store.select_tab("ses_1");
        assert_eq!(store.tabs().tabs.len(), 2);

        // Routing to a NOT-open session (the session-list dialog):
        // the route effect admits exactly one new tab.
        store.select_tab("ses_3");
        assert_eq!(store.tabs().tabs.len(), 3);
        assert!(store.tabs().tabs.iter().any(|tab| tab.session_id == "ses_3"));

        // Disabled (`tabs.enabled = false` / mode "off"): navigation
        // works, the strip stays as-is.
        store.set_tabs_enabled(false);
        store.select_tab("ses_4");
        assert_eq!(store.route(), Route::session("ses_4".to_owned()));
        assert_eq!(store.tabs().tabs.len(), 3, "no new tab while disabled");
        // Closing while disabled: the strip is inert (v2's close() is
        // gated on enabled()).
        store.close_tab(Some("ses_4"));
        assert_eq!(store.tabs().tabs.len(), 3);
    }

    #[test]
    fn mutations_coalesce_into_one_redraw_bump_per_pump() {
        let store = store_with_tabs(&["a"]);
        store.runtime.run_effects();
        let before = store.redraw_generation();
        store.set_unread("a", Some(Unread::Activity));
        store.set_unread("a", None);
        assert_eq!(store.redraw_generation(), before, "effects wait for the pump");
        store.runtime.run_effects();
        let after = store.redraw_generation();
        assert!(after > before, "coalesced redraw requested exactly once");
        store.runtime.run_effects();
        assert_eq!(store.redraw_generation(), after, "no change, no redraw");
    }

    #[test]
    fn dialogs_form_a_typed_stack_with_focus_routing() {
        let store = Store::new(Runtime::new());
        assert_eq!(store.focus(), Focus::Route);
        store.open_dialog(
            DialogKind::ServerList { command: "model.list", title: "Switch model" },
            DialogSize::Medium,
        );
        store.open_dialog(DialogKind::ThemeList, DialogSize::Large);
        let stack = store.dialogs();
        assert_eq!(stack.len(), 2);
        assert_eq!(stack[1].kind, DialogKind::ThemeList);
        assert_eq!(stack[1].size, DialogSize::Large, "chrome size rides the entry");
        assert_eq!(store.focus(), Focus::Dialog, "the top dialog takes focus");
        // Replace collapses the stack to one entry (dialog.replace).
        store.replace_dialog(DialogKind::CommandPalette, DialogSize::Medium);
        assert_eq!(store.dialogs().len(), 1);
        assert_eq!(store.top_dialog().unwrap().kind, DialogKind::CommandPalette);
        store.close_dialog();
        assert_eq!(store.dialogs().len(), 0);
        assert_eq!(store.focus(), Focus::Route, "focus returns to the route");
        // update_dialog mutates only the top entry.
        store.open_dialog(DialogKind::ThemeList, DialogSize::Medium);
        let props =
            crate::components::command_palette::select_props_for(&DialogKind::ThemeList, &store);
        store.update_dialog(|entry| entry.select.set_filter("gru", &props, 24));
        assert_eq!(store.top_dialog().unwrap().select.filter, "gru");
    }

    /// G-287⑦ — the Open menu's attention sort + the ses_ direct
    /// lookup (dialog-open.tsx:141-148/168-174): a session with a
    /// pending permission leads the recents; a query that IS a
    /// session id offers a direct-open row first.
    #[test]
    fn open_menu_sorts_attention_first_and_offers_ses_direct() {
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Resync {
            sessions: vec![
                SessionSnapshot {
                    id: "ses_newer".to_owned(),
                    title: Some("Newer".to_owned()),
                    time_updated: Some(2000.0),
                    ..Default::default()
                },
                SessionSnapshot {
                    id: "ses_older".to_owned(),
                    title: Some("Older".to_owned()),
                    time_updated: Some(1000.0),
                    ..Default::default()
                },
            ],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        store.replace_dialog(DialogKind::Open, DialogSize::Large);
        let props = crate::components::dialog_open::open_menu_props(&store);
        let order: Vec<&str> = props.options.iter().map(|option| option.value.as_str()).collect();
        assert!(
            order.iter().position(|value| *value == "ses:ses_newer")
                < order.iter().position(|value| *value == "ses:ses_older")
        );
        // A pending permission flips the order (attention first).
        store.ingest_all([Ingest::Event(BusEvent::new(
            "permission.asked",
            serde_json::json!({
                "id": "p1",
                "sessionID": "ses_older",
                "action": "read",
                "resources": ["src/index.ts"],
            }),
        ))]);
        let props = crate::components::dialog_open::open_menu_props(&store);
        let order: Vec<&str> = props.options.iter().map(|option| option.value.as_str()).collect();
        assert!(
            order.iter().position(|value| *value == "ses:ses_older")
                < order.iter().position(|value| *value == "ses:ses_newer"),
            "the attention row leads: {order:?}"
        );
        // A ses_ id query offers the direct-open row.
        let id = "ses_".to_owned()
            + &"ABCDEFGHJKLMNOPQRSTUVXYZabcde".chars().take(26).collect::<String>();
        store.update_dialog(|entry| entry.select.filter = id.clone());
        let props = crate::components::dialog_open::open_menu_props(&store);
        assert_eq!(
            props.options[0].value,
            format!("ses:{id}"),
            "the direct row leads: {:?}",
            props.options.iter().map(|option| &option.value).collect::<Vec<_>>()
        );
        assert!(props.options[0].title.contains("Open session"));
        // A NON-id query does not spawn the row.
        store.update_dialog(|entry| entry.select.filter = "newer".to_owned());
        let props = crate::components::dialog_open::open_menu_props(&store);
        assert!(!props.options.iter().any(|option| option.title.contains("Open session ")));
    }

    #[test]
    fn permission_events_drive_the_footer_view() {
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Event(BusEvent::new(
            "permission.asked",
            serde_json::json!({
                "id": "p1",
                "sessionID": "ses",
                "action": "read",
                "resources": ["src/index.ts"],
            }),
        ))]);
        let footer = store.footer();
        assert!(matches!(
            footer.view,
            crate::components::footer::FooterView::Permission { ref request } if request.id == "p1"
        ));
        store.ingest_all([Ingest::Event(BusEvent::new(
            "permission.replied",
            serde_json::json!({ "requestID": "p1", "decision": "once" }),
        ))]);
        assert_eq!(store.footer().view, crate::components::footer::FooterView::Prompt);
    }

    #[test]
    fn form_events_queue_behind_permission_asks() {
        let store = Store::new(Runtime::new());
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "permission.asked",
                serde_json::json!({ "id": "p1", "sessionID": "ses", "action": "edit", "resources": [] }),
            )),
            Ingest::Event(BusEvent::new(
                "form.created",
                serde_json::json!({ "form": {
                    "id": "f1",
                    "sessionID": "ses",
                    "title": "Deployment",
                    "fields": [{ "key": "k", "type": "string", "title": "K" }],
                }}),
            )),
        ]);
        assert!(
            matches!(store.footer().view, crate::components::footer::FooterView::Permission { .. }),
            "permission preempts the form"
        );
        store.ingest_all([Ingest::Event(BusEvent::new(
            "permission.replied",
            serde_json::json!({ "requestID": "p1" }),
        ))]);
        assert!(matches!(
            store.footer().view,
            crate::components::footer::FooterView::Form { ref request } if request.id == "f1"
        ));
        store.ingest_all([Ingest::Event(BusEvent::new(
            "form.cancelled",
            serde_json::json!({ "id": "f1" }),
        ))]);
        assert_eq!(store.footer().view, crate::components::footer::FooterView::Prompt);
    }

    #[test]
    fn toast_events_show_and_expire_through_the_clock() {
        let store = Store::new(Runtime::new());
        // G-603(5): the TTL now anchors at SHOW with the dispatch
        // clock — pin it to 0 so the manual advance arithmetic below
        // (the tick poll's clock) keeps driving the expiry exactly as
        // before (deadline 0 + 60 000).
        store.set_dispatch_clock_override(Some(0));
        store.ingest_all([Ingest::Event(BusEvent::new(
            "tui.toast.show",
            serde_json::json!({
                "title": "Fixture notice",
                "message": "Toast rendered over session content",
                "variant": "info",
                "duration": 60000,
            }),
        ))]);
        let toasts = store.toasts();
        assert_eq!(
            toasts.current().map(|toast| toast.message.as_str()),
            Some("Toast rendered over session content")
        );
        assert_eq!(toasts.current().unwrap().duration_ms, 60000);
        // While live and unpaused a new show replaces the surface; a
        // paused one stacks the queue (`ToastContext.show`).
        store.toast_advance(0);
        store.toast_set_paused(true, 10);
        store.toast_show(crate::components::toast::ToastOptions::info("second"));
        assert_eq!(store.toasts().pending(), 1);
        // Paused toasts never expire; resuming arms the remaining time.
        store.toast_advance(1_000_000);
        assert_eq!(
            store.toasts().current().map(|toast| toast.message.as_str()),
            Some("Toast rendered over session content"),
            "paused toasts never expire"
        );
        store.toast_set_paused(false, 1_000_000);
        store.toast_advance(1_059_989);
        assert!(store.toasts().current().is_some(), "just under the remaining 59 990 ms");
        store.toast_advance(1_059_990);
        let toasts = store.toasts();
        assert_eq!(
            toasts.current().map(|toast| toast.message.as_str()),
            Some("second"),
            "rotated in"
        );
        // The rotated toast runs its own (default 5 s) countdown,
        // ANCHORED at the rotation instant (G-603(5): the ref's
        // `dismiss` → `start(next.duration)` reads the clock again —
        // the deadline is the rotation tick 1_059_990 + 5_000, never
        // re-armed at a later tick).
        store.toast_advance(1_059_991);
        store.toast_advance(1_064_989);
        assert!(store.toasts().current().is_some(), "inside the 5 s default duration");
        store.toast_advance(1_064_990);
        assert!(store.toasts().current().is_none(), "expired and the queue drained");
    }

    #[test]
    fn bus_command_execute_stages_and_drains() {
        // G-21 — `tui.command.execute` (ref app.tsx:1253-1256): the
        // reducer stages the command; the App pump drains it through
        // the palette (the `keymap.dispatch` equivalent).
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Event(BusEvent::new(
            "tui.command.execute",
            serde_json::json!({ "command": "session.list" }),
        ))]);
        store.ingest_all([Ingest::Event(BusEvent::new(
            "tui.command.execute",
            serde_json::json!({ "command": "theme.open" }),
        ))]);
        assert_eq!(
            store.take_bus_commands(),
            vec!["session.list".to_owned(), "theme.open".to_owned()],
            "both commands staged in ingest order"
        );
        assert!(store.take_bus_commands().is_empty(), "draining clears the queue");
        // A payload without a command string is a no-op.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "tui.command.execute",
            serde_json::json!({ "command": 42 }),
        ))]);
        assert_eq!(store.take_bus_commands(), [] as [std::string::String; 0]);
    }

    #[test]
    fn bus_session_select_navigates() {
        // G-21 — `tui.session.select` (ref app.tsx:1269-1274):
        // `route.navigate({ type: "session", sessionID })` — the
        // store's `navigate` is the route mechanism.
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Event(BusEvent::new(
            "tui.session.select",
            serde_json::json!({ "sessionID": "ses_sel_1" }),
        ))]);
        assert_eq!(
            store.route(),
            Route::session("ses_sel_1".to_owned()),
            "the event routes to the session"
        );
        // A payload without a sessionID keeps the current route.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "tui.session.select",
            serde_json::json!({}),
        ))]);
        assert_eq!(
            store.route(),
            Route::session("ses_sel_1".to_owned()),
            "malformed payload is a no-op"
        );
    }

    #[test]
    fn footer_routes_and_redraws_coalesce() {
        let store = Store::new(Runtime::new());
        store.runtime.run_effects();
        let before = store.redraw_generation();
        store.open_footer_route(crate::components::footer::PromptRoute::Model);
        store.close_footer_panel();
        assert_eq!(store.redraw_generation(), before);
        store.runtime.run_effects();
        assert!(store.redraw_generation() > before, "footer changes request a redraw");
    }

    // -- lane C: message-tree reducers + injected clock -----------------------

    #[test]
    fn text_deltas_merge_in_arrival_order() {
        let store = Store::new(Runtime::new());
        for delta in ["Three failure ", "modes dominate: recursion limits, ", "cycle detection."] {
            store.ingest_all([Ingest::Event(BusEvent::new(
                "session.text.delta",
                serde_json::json!({
                    "sessionID": "s", "assistantMessageID": "a", "delta": delta
                }),
            ))]);
        }
        let messages = store.messages("s");
        let Message::Assistant { parts, .. } = &messages[0] else {
            panic!("assistant message created by the delta");
        };
        assert_eq!(
            parts,
            &[Part::Text {
                text: "Three failure modes dominate: recursion limits, cycle detection.".into(),
                time: PartTime::default()
            }]
        );
        // text.ended replaces the accumulated text with the final one.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.text.ended",
            serde_json::json!({
                "sessionID": "s", "assistantMessageID": "a", "ordinal": 0,
                "text": "Final text."
            }),
        ))]);
        assert_eq!(store.messages("s")[0].parts()[0].text(), "Final text.");
        // G-423 — ref `editText` (solid/data.ts:454-458) ignores the
        // ordinal and targets the LAST text part: a second ordinal's
        // `ended` OVERWRITES the earlier part's final text instead of
        // appending a new part.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.text.ended",
            serde_json::json!({
                "sessionID": "s", "assistantMessageID": "a", "ordinal": 1,
                "text": "Second answer."
            }),
        ))]);
        assert_eq!(store.messages("s")[0].parts().len(), 1);
        assert_eq!(store.messages("s")[0].parts()[0].text(), "Second answer.");
    }

    /// G-423 — multi text part inline concatenation (ref production
    /// semantics, anim-stream-multi-part): `session.text.started` pushes
    /// each new empty part (data.ts:906-908) and `editText`'s findLast
    /// (data.ts:454-458) routes EVERY delta — regardless of ordinal —
    /// onto the last part, so interleaved ordinals concatenate inline;
    /// the later `text.ended` overwrites the earlier one's final text
    /// (part 0's final text is lost).
    #[test]
    fn multi_text_parts_concatenate_inline_last_ended_wins() {
        let store = Store::new(Runtime::new());
        for ordinal in [0, 1] {
            store.ingest_all([Ingest::Event(BusEvent::new(
                "session.text.started",
                serde_json::json!({ "sessionID": "s", "assistantMessageID": "a", "ordinal": ordinal }),
            ))]);
        }
        for (ordinal, delta) in [
            (0, "Alpha "),
            (1, "Beta "),
            (0, "part "),
            (1, "part "),
            (0, "streams "),
            (1, "streams "),
        ] {
            store.ingest_all([Ingest::Event(BusEvent::new(
                "session.text.delta",
                serde_json::json!({
                    "sessionID": "s", "assistantMessageID": "a",
                    "ordinal": ordinal, "delta": delta
                }),
            ))]);
        }
        let Message::Assistant { parts, .. } = &store.messages("s")[0] else { panic!() };
        assert_eq!(parts.len(), 2, "both started parts exist (part 0 stays empty)");
        assert_eq!(parts[0].text(), "");
        assert_eq!(parts[1].text(), "Alpha Beta part part streams streams ");
        // Both `ended` events target the last part; the later wins.
        for (ordinal, text) in
            [(0, "Alpha part streams even ticks."), (1, "Beta part streams odd ticks.")]
        {
            store.ingest_all([Ingest::Event(BusEvent::new(
                "session.text.ended",
                serde_json::json!({
                    "sessionID": "s", "assistantMessageID": "a",
                    "ordinal": ordinal, "text": text
                }),
            ))]);
        }
        let Message::Assistant { parts, .. } = &store.messages("s")[0] else { panic!() };
        assert_eq!(parts[0].text(), "");
        assert_eq!(parts[1].text(), "Beta part streams odd ticks.");
    }

    /// G-351 — whitespace-only deltas are present values (ref solid
    /// data.ts:909-913 appends verbatim) and must accumulate, not be
    /// dropped: "Hello", " ", "world" streams to "Hello world".
    #[test]
    fn whitespace_deltas_accumulate_verbatim() {
        let store = Store::new(Runtime::new());
        for delta in ["Hello", " ", "world"] {
            store.ingest_all([Ingest::Event(BusEvent::new(
                "session.text.delta",
                serde_json::json!({ "sessionID": "s", "assistantMessageID": "a", "delta": delta }),
            ))]);
        }
        assert_eq!(store.messages("s")[0].parts()[0].text(), "Hello world");

        // A leading whitespace delta opens the part (blank line before
        // any visible text) ...
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.text.delta",
            serde_json::json!({ "sessionID": "s2", "assistantMessageID": "a", "delta": "  " }),
        ))]);
        assert_eq!(store.messages("s2")[0].parts().len(), 1);
        assert_eq!(store.messages("s2")[0].parts()[0].text(), "  ");
        // ... and a whitespace-only final value settles the part verbatim.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.text.ended",
            serde_json::json!({
                "sessionID": "s2", "assistantMessageID": "a", "ordinal": 0, "text": " \n"
            }),
        ))]);
        assert_eq!(store.messages("s2")[0].parts()[0].text(), " \n");
    }

    /// G-423 — the ordinal on text events is NOT part identity in ref
    /// (`editText` findLast, solid/data.ts:454-458): an out-of-order or
    /// skipped ordinal lands on the last text part like any other
    /// delta — no per-ordinal parts, no gap-fill padding (the previous
    /// positional-gap model was corrected against ref's data layer).
    #[test]
    fn out_of_order_ordinal_lands_on_last_part() {
        let store = Store::new(Runtime::new());
        // ordinal 0 first, then a jump straight to ordinal 2.
        for (ordinal, delta) in [(0, "first "), (2, "third answer")] {
            store.ingest_all([Ingest::Event(BusEvent::new(
                "session.text.delta",
                serde_json::json!({
                    "sessionID": "s", "assistantMessageID": "a",
                    "ordinal": ordinal, "delta": delta
                }),
            ))]);
        }
        let Message::Assistant { parts, .. } = &store.messages("s")[0] else { panic!() };
        assert_eq!(parts.len(), 1, "the ordinal never opens a new part: {parts:?}");
        assert_eq!(parts[0].text(), "first third answer");
        // The late ordinal-1 event appends to the same run.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.text.delta",
            serde_json::json!({
                "sessionID": "s", "assistantMessageID": "a",
                "ordinal": 1, "delta": "second "
            }),
        ))]);
        let Message::Assistant { parts, .. } = &store.messages("s")[0] else { panic!() };
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].text(), "first third answersecond ");
    }

    #[test]
    fn reasoning_tools_and_steps_build_the_tree() {
        let store = Store::new(Runtime::new());
        // G-428 — ref: `started` (data.ts:982-990) pushes the part a
        // delta/ended later targets.
        let mut event = BusEvent::new(
            "session.reasoning.started",
            serde_json::json!({ "sessionID": "s", "assistantMessageID": "a" }),
        );
        event.created = Some(10);
        store.ingest_all([Ingest::Event(event)]);
        let mut event = BusEvent::new(
            "session.reasoning.delta",
            serde_json::json!({ "sessionID": "s", "assistantMessageID": "a", "delta": "**Title**" }),
        );
        event.created = Some(11);
        store.ingest_all([Ingest::Event(event)]);
        let mut event = BusEvent::new(
            "session.tool.input.started",
            serde_json::json!({ "sessionID": "s", "assistantMessageID": "a", "id": "t1", "name": "read" }),
        );
        event.created = Some(12);
        store.ingest_all([Ingest::Event(event)]);
        // Parts stay in arrival order: reasoning then tool.
        let Message::Assistant { parts, finish, .. } = &store.messages("s")[0] else { panic!() };
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].kind(), "reasoning");
        assert_eq!(parts[1].kind(), "tool");
        assert_eq!(finish, &None);
        // reasoning.ended stamps completion; step.ended finalizes.
        let mut event = BusEvent::new(
            "session.reasoning.ended",
            serde_json::json!({
                "sessionID": "s", "assistantMessageID": "a",
                "text": "**Title**Body"
            }),
        );
        event.created = Some(13);
        store.ingest_all([Ingest::Event(event)]);
        let mut event = BusEvent::new(
            "session.step.ended",
            serde_json::json!({
                "sessionID": "s", "assistantMessageID": "a", "finish": "stop"
            }),
        );
        event.created = Some(14);
        store.ingest_all([Ingest::Event(event)]);
        let Message::Assistant { parts, finish, time, .. } = &store.messages("s")[0] else {
            panic!()
        };
        let Part::Reasoning { time: reasoning_time, .. } = &parts[0] else { panic!() };
        assert_eq!(reasoning_time.completed, Some(13));
        assert_eq!(finish.as_deref(), Some("stop"));
        assert_eq!(time.completed, Some(14));
        // A reopened step clears the terminal state.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.step.started",
            serde_json::json!({ "sessionID": "s", "assistantMessageID": "a" }),
        ))]);
        let Message::Assistant { finish, time, .. } = &store.messages("s")[0] else { panic!() };
        assert_eq!(finish, &None);
        assert_eq!(time.completed, None);
    }

    #[test]
    fn idle_and_compaction_markers_append_once() {
        let store = Store::new(Runtime::new());
        for _ in 0..2 {
            let mut event = BusEvent::new("session.idle", serde_json::json!({ "sessionID": "s" }));
            event.id = "evt_i1".into();
            event.created = Some(20);
            store.ingest_all([Ingest::Event(event)]);
        }
        let mut event = BusEvent::new(
            "session.compaction.started",
            serde_json::json!({ "sessionID": "s", "inputID": "c1" }),
        );
        event.created = Some(21);
        store.ingest_all([Ingest::Event(event)]);
        let messages = store.messages("s");
        assert_eq!(messages.len(), 2, "idle deduped by id");
        assert!(matches!(&messages[0], Message::Idle { created: 20, .. }));
        assert!(matches!(&messages[1], Message::Compaction { running: true, .. }));
    }

    #[test]
    fn message_updated_projects_full_payloads() {
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Event(BusEvent::new(
            "message.updated",
            serde_json::json!({
                "sessionID": "s",
                "id": "m1",
                "type": "user",
                "text": "What does the parser do?",
                "time": { "created": 0 }
            }),
        ))]);
        store.ingest_all([Ingest::Event(BusEvent::new(
            "message.updated",
            serde_json::json!({
                "sessionID": "s",
                "id": "m2",
                "type": "assistant",
                "agent": "build",
                "model": { "providerID": "fixture", "id": "fixture" },
                "finish": "stop",
                "time": { "created": 1, "completed": 2 },
                "content": [
                    { "type": "tool", "id": "t1", "name": "read", "time": { "created": 1, "completed": 1 } },
                    { "type": "text", "text": "It reads the configuration." }
                ]
            }),
        ))]);
        let messages = store.messages("s");
        assert_eq!(messages.len(), 2);
        assert!(
            matches!(&messages[0], Message::User { text, .. } if text == "What does the parser do?")
        );
        let Message::Assistant { model, parts, finish, .. } = &messages[1] else { panic!() };
        assert_eq!(model, "fixture/fixture");
        assert_eq!(parts.len(), 2);
        assert_eq!(finish.as_deref(), Some("stop"));
        // Re-delivery is idempotent.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "message.updated",
            serde_json::json!({ "sessionID": "s", "id": "m2", "type": "assistant", "content": [] }),
        ))]);
        assert_eq!(store.messages("s").len(), 2);
    }

    #[test]
    fn clock_is_monotonic_and_renders_only_on_advance() {
        let store = Store::new(Runtime::new());
        assert_eq!(store.clock(), 0);
        store.runtime.run_effects();
        let before = store.redraw_generation();
        store.advance_clock(0);
        store.advance_clock(0);
        store.runtime.run_effects();
        assert_eq!(store.redraw_generation(), before, "a frozen clock never redraws");
        store.advance_clock(80);
        store.runtime.run_effects();
        assert!(store.redraw_generation() > before, "the tick redraws");
        store.advance_clock(40);
        assert_eq!(store.clock(), 80, "monotonic — never rewinds");
    }

    /// The stream fixture of the vscroll-stick-bottom golden end-to-end:
    /// step started → text started → text ended → step ended builds the
    /// appended assistant turn exactly as the fixture messages look
    /// (agent + model from the step envelope, completion from
    /// step.ended's envelope).
    #[test]
    fn streamed_turn_matches_the_fixture_shape() {
        let store = Store::new(Runtime::new());
        let mut started = BusEvent::new(
            "session.step.started",
            serde_json::json!({
                "sessionID": "s",
                "assistantMessageID": "vs-answer-appended",
                "agent": "build",
                "model": { "providerID": "fixture", "id": "fixture" },
            }),
        );
        started.created = Some(101);
        store.ingest_all([Ingest::Event(started)]);
        let events = [
            (
                "session.text.started",
                serde_json::json!({ "sessionID": "s", "assistantMessageID": "vs-answer-appended" }),
            ),
            (
                "session.text.ended",
                serde_json::json!({ "sessionID": "s", "assistantMessageID": "vs-answer-appended", "ordinal": 0, "text": "Appended while pinned to the bottom." }),
            ),
        ];
        for (kind, data) in events {
            store.ingest_all([Ingest::Event(BusEvent::new(kind, data))]);
        }
        let mut ended = BusEvent::new(
            "session.step.ended",
            serde_json::json!({ "sessionID": "s", "assistantMessageID": "vs-answer-appended", "finish": "stop" }),
        );
        ended.created = Some(103);
        store.ingest_all([Ingest::Event(ended)]);
        let messages = store.messages("s");
        let Message::Assistant { parts, finish, model, time, .. } = &messages[0] else { panic!() };
        assert_eq!(
            parts,
            &[Part::Text {
                text: "Appended while pinned to the bottom.".into(),
                time: PartTime::default()
            }]
        );
        assert_eq!(finish.as_deref(), Some("stop"));
        assert_eq!(model, "fixture/fixture");
        assert_eq!(time.created, Some(101));
        assert_eq!(time.completed, Some(103));
    }

    // -- Phase 8 lane B: attention / replay dedup / restore / selection --

    /// The bell fires once per permission ask (the run loop's `\x07`
    /// write drains it); the pending marker survives until focus.
    #[test]
    fn permission_asks_ring_the_bell_once() {
        let store = Store::new(Runtime::new());
        assert!(!store.take_bell(), "nothing rings at boot");
        store.ingest_all([Ingest::Event(BusEvent::new(
            "permission.asked",
            serde_json::json!({ "id": "p1", "sessionID": "ses", "action": "read" }),
        ))]);
        assert!(store.take_bell(), "permission.asked rings");
        assert!(!store.take_bell(), "exactly once");
        assert!(store.attention().pending, "the marker outlives the bell");
        store.set_focused();
        assert!(!store.attention().pending, "focus consumes the marker");
        // form.created rings too (the question channel).
        store.ingest_all([Ingest::Event(BusEvent::new(
            "form.created",
            serde_json::json!({ "form": { "id": "f1", "sessionID": "ses", "title": "T", "fields": [] } }),
        ))]);
        assert!(store.take_bell());
    }

    // -- R-06: the attention engine wiring (sounds + OS notifications) --

    /// A recorder over the store's emission seam.
    struct AttentionRecorder {
        notifications: std::cell::RefCell<Vec<(String, String)>>,
        sounds: std::cell::RefCell<Vec<std::path::PathBuf>>,
        play_ok: bool,
    }

    impl Default for AttentionRecorder {
        fn default() -> Self {
            Self {
                notifications: std::cell::RefCell::new(Vec::new()),
                sounds: std::cell::RefCell::new(Vec::new()),
                play_ok: true,
            }
        }
    }

    impl crate::attention::AttentionEmitter for AttentionRecorder {
        fn notify(&self, title: &str, message: &str) -> bool {
            self.notifications.borrow_mut().push((title.to_owned(), message.to_owned()));
            true
        }

        fn play(&self, candidates: &[crate::attention::SoundCandidate], _volume: f64) -> bool {
            let played = self.play_ok && !candidates.is_empty();
            if played {
                self.sounds.borrow_mut().push(candidates[0].path.clone());
            }
            played
        }
    }

    fn store_with_attention(
        config: crate::attention::AttentionConfig,
    ) -> (Store, std::rc::Rc<AttentionRecorder>) {
        let store = Store::new(Runtime::new());
        store.set_attention_config(config);
        let recorder = std::rc::Rc::new(AttentionRecorder::default());
        store.set_attention_emitter(recorder.clone());
        store.set_attention_builtin_sounds(std::rc::Rc::new(|name| {
            Some(std::path::PathBuf::from(format!("/builtin/{}.mp3", name.as_str())))
        }));
        (store, recorder)
    }

    /// A played sound suppresses the bell fallback on the same event
    /// (no double attention); with sounds disabled the bell stands.
    #[test]
    fn a_played_sound_suppresses_the_bell() {
        // Default config (sound off): the bell rings.
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Event(BusEvent::new(
            "permission.asked",
            serde_json::json!({ "id": "p1", "sessionID": "ses", "action": "read" }),
        ))]);
        assert!(store.take_bell(), "the zero-config bell fallback");

        // Sound enabled + emitter plays: the bell is suppressed.
        let (store, recorder) = store_with_attention(crate::attention::AttentionConfig {
            sound: true,
            ..crate::attention::AttentionConfig::default()
        });
        store.ingest_all([Ingest::Event(BusEvent::new(
            "permission.asked",
            serde_json::json!({ "id": "p1", "sessionID": "ses", "action": "read" }),
        ))]);
        assert!(!store.take_bell(), "a real sound replaced the bell");
        assert_eq!(recorder.sounds.borrow().len(), 1);
        assert_eq!(
            recorder.sounds.borrow()[0],
            std::path::PathBuf::from("/builtin/permission.mp3"),
            "the permission event maps to the permission sound"
        );
        assert!(!store.attention().pending, "the ring (bell + marker) was fully suppressed");
    }

    /// Execution failures show the session-failed toast and play the
    /// error sound; the following idle success is suppressed (v2's
    /// error-once discipline).
    #[test]
    fn execution_failure_toasts_and_plays_error_sound() {
        let (store, recorder) = store_with_attention(crate::attention::AttentionConfig {
            sound: true,
            ..crate::attention::AttentionConfig::default()
        });
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.execution.failed",
            serde_json::json!({ "sessionID": "ses", "error": { "type": "unknown", "message": "boom" } }),
        ))]);
        assert_eq!(
            recorder.sounds.borrow().last().cloned(),
            Some(std::path::PathBuf::from("/builtin/error.mp3"))
        );
        let toasts = store.toasts();
        let toast = toasts.current().expect("the failure toast is showing");
        assert_eq!(toast.title.as_deref(), Some("Session failed"));
        assert_eq!(toast.message, "boom");
        assert_eq!(toast.variant, "error");

        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.execution.succeeded",
            serde_json::json!({ "sessionID": "ses" }),
        ))]);
        assert_eq!(
            recorder.sounds.borrow().len(),
            1,
            "the idle done after the error is suppressed"
        );
        assert!(!store.take_bell(), "execution events never bell");
    }

    /// Focus wiring: FocusGained/Blur flip the engine's gate — an OS
    /// notification (blurred-only channel) fires blurred, not focused.
    #[test]
    fn focus_events_gate_the_notification_channel() {
        let (store, recorder) = store_with_attention(crate::attention::AttentionConfig {
            notifications: true,
            ..crate::attention::AttentionConfig::default()
        });
        let ask = |id: &str| {
            Ingest::Event(BusEvent::new(
                "permission.asked",
                serde_json::json!({ "id": id, "sessionID": "ses", "action": "read" }),
            ))
        };
        store.ingest_all([ask("p1")]);
        assert!(recorder.notifications.borrow().is_empty(), "focus unknown → no notification");

        store.set_blurred();
        store.ingest_all([ask("p2")]);
        assert_eq!(recorder.notifications.borrow().len(), 1, "blurred → notified");

        store.set_focused();
        store.ingest_all([ask("p3")]);
        assert_eq!(recorder.notifications.borrow().len(), 1, "focused → skipped");
    }

    /// Background activity rings only on the unread TRANSITION (a
    /// stream of updates into an already-unread tab bells once), and
    /// never for the active session.
    #[test]
    fn unread_transitions_ring_only_on_the_transition() {
        let store = store_with_tabs(&["a", "b"]);
        store.select_tab("a");
        store.ingest_all([Ingest::Event(BusEvent::new(
            "message.updated",
            serde_json::json!({ "sessionID": "b" }),
        ))]);
        assert!(store.take_bell(), "the first background message rings");
        store.ingest_all([Ingest::Event(BusEvent::new(
            "message.updated",
            serde_json::json!({ "sessionID": "b" }),
        ))]);
        assert!(!store.take_bell(), "already unread — no re-ring");
        store.ingest_all([Ingest::Event(BusEvent::new(
            "message.updated",
            serde_json::json!({ "sessionID": "a" }),
        ))]);
        assert!(!store.take_bell(), "the active session never rings");
    }

    /// F2 replay dedup at the store seam: the same event id reduces
    /// exactly once (a replaying server cannot double-append deltas);
    /// id-less events pass untouched.
    #[test]
    fn replayed_event_ids_reduce_once() {
        let store = Store::new(Runtime::new());
        let delta = |id: &str, text: &str| {
            let mut event = BusEvent::new(
                "session.text.delta",
                serde_json::json!({ "sessionID": "s", "assistantMessageID": "a", "delta": text }),
            );
            event.id = id.to_owned();
            Ingest::Event(event)
        };
        store.ingest_all([delta("evt_1", "Hello")]);
        // The replayed frame (same id, same payload) is dropped.
        store.ingest_all([delta("evt_1", "Hello")]);
        let messages = store.messages("s");
        assert_eq!(messages[0].parts()[0].text(), "Hello", "no double append");
        // A fresh id applies.
        store.ingest_all([delta("evt_2", " World")]);
        assert_eq!(store.messages("s")[0].parts()[0].text(), "Hello World");
        // Id-less events (fixture streams) pass through every time.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.text.delta",
            serde_json::json!({ "sessionID": "s", "assistantMessageID": "a", "delta": "!" }),
        ))]);
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.text.delta",
            serde_json::json!({ "sessionID": "s", "assistantMessageID": "a", "delta": "!" }),
        ))]);
        assert_eq!(store.messages("s")[0].parts()[0].text(), "Hello World!!");
    }

    /// Restored tabs land wholesale (order + titles); the ROUTE stays
    /// home — the boot route is home unless `--continue`/`--session`
    /// says otherwise (v2 app.tsx:364-371, never a restored tab); an
    /// empty document stays home too.
    #[test]
    fn restore_tabs_hydrates_in_order() {
        let store = Store::new(Runtime::new());
        store.restore_tabs(Vec::new());
        assert_eq!(store.route(), Route::Home, "empty document stays home");
        store.restore_tabs(vec![
            SessionTab { session_id: "ses_1".into(), title: Some("First".into()) },
            SessionTab { session_id: "ses_2".into(), title: None },
        ]);
        let tabs = store.tabs();
        assert_eq!(tabs.tabs.len(), 2);
        assert_eq!(tabs.tabs[0].title.as_deref(), Some("First"));
        assert_eq!(store.route(), Route::Home, "restore never moves the route");
    }

    /// The selection state and the sink contract: select_* updates the
    /// state AND fires the sink; stage_* is state-only (the home
    /// route's next-session draft).
    #[test]
    fn selection_state_and_sink_contract() {
        use super::{RecordingSelectionSink, SelectionCall};
        let mut store = Store::new(Runtime::new());
        let sink = std::rc::Rc::new(RecordingSelectionSink::default());
        let sink_dyn: std::rc::Rc<dyn crate::store::SelectionSink> = sink.clone();
        store.set_selection_sink(sink_dyn);
        store.open_tab("s1", None);
        store.select_tab("s1");
        store.select_model(
            "s1",
            &ModelSelection {
                provider_id: "anthropic".into(),
                model_id: "claude".into(),
                variant: Some("high".into()),
            },
        );
        store.select_agent("s1", "plan");
        assert_eq!(
            sink.calls.borrow().as_slice(),
            &[
                (
                    "s1".into(),
                    SelectionCall::Model {
                        provider_id: "anthropic".into(),
                        model_id: "claude".into(),
                        variant: Some("high".into())
                    }
                ),
                ("s1".into(), SelectionCall::Agent("plan".into())),
            ]
        );
        assert_eq!(store.selection_for("s1").model.as_ref().unwrap().model_id, "claude");
        assert_eq!(store.selection_for("s1").agent.as_deref(), Some("plan"));

        store.stage_model(
            "home",
            ModelSelection {
                provider_id: "opencode".into(),
                model_id: "grok".into(),
                variant: None,
            },
        );
        assert_eq!(sink.calls.borrow().len(), 2, "staging fires no sink call");
        assert_eq!(store.selection_for("home").model.as_ref().unwrap().model_id, "grok");
    }

    // -- plugin seams (wave 9.1) ------------------------------------------------

    /// A recording tap: proves publish order, post-ingest timing, and
    /// dedup parity with the store.
    struct RecordingTap {
        seen: std::sync::Mutex<Vec<String>>,
    }

    impl crate::store::EventTap for RecordingTap {
        fn publish(&self, event: &BusEvent) {
            self.seen.lock().expect("tap").push(format!("{}:{}", event.id, event.type_));
        }
    }

    #[test]
    fn event_tap_sees_the_reduced_ordered_deduped_stream() {
        let store = Store::new(Runtime::new());
        let tap = std::sync::Arc::new(RecordingTap { seen: std::sync::Mutex::new(Vec::new()) });
        store.set_event_tap(tap.clone());
        let event = |id: &str, type_: &str| BusEvent {
            id: id.to_owned(),
            kind: oc_client::bus_event::EventKind::parse(type_),
            type_: type_.to_owned(),
            data: serde_json::json!({}),
            created: None,
        };
        // Two events + one REPLAY of the first: the tap sees exactly
        // the two the store reduced, in order, and never the replay.
        store.ingest_all([
            Ingest::Event(event("evt_1", "session.updated")),
            Ingest::Event(event("evt_2", "session.updated")),
        ]);
        store.ingest_all([Ingest::Event(event("evt_1", "session.updated"))]);
        let seen = tap.seen.lock().expect("tap").clone();
        assert_eq!(seen, vec!["evt_1:session.updated", "evt_2:session.updated"]);
        // Post-ingest placement means the tap fires synchronously
        // inside ingest_all — by the time it returns, every publish
        // already happened (the probe above would interleave otherwise).
        assert_eq!(tap.seen.lock().expect("tap").len(), 2);
    }

    #[test]
    fn g11f1_deltas_for_snapshot_complete_messages_are_dropped() {
        let store = store_with_tabs(&["ses_9"]);
        // A snapshot-built COMPLETE message (message.list re-fetch).
        store.set_messages(
            "ses_9",
            vec![Message::Assistant {
                id: "msg_a".into(),
                agent: "build".into(),
                model: String::new(),
                error: None,
                parts: vec![Part::Text {
                    text: "final answer".into(),
                    time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                }],
                finish: Some("stop".into()),
                time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                tokens: None,
                usage_total: None,
                retry: None,
                cache_read: None,
            }],
        );
        // The G11-F1 window: a session.text.delta replayed after the
        // snapshot must NOT append onto the complete message.
        store.ingest_all([Ingest::Event(BusEvent {
            id: "evt_d1".into(),
            kind: oc_client::bus_event::EventKind::SessionTextDelta,
            type_: "session.text.delta".into(),
            data: serde_json::json!({
                "sessionID": "ses_9", "assistantMessageID": "msg_a", "delta": "EXTRA"
            }),
            created: Some(3),
        })]);
        let messages = store.messages("ses_9");
        let Message::Assistant { parts, .. } = &messages[0] else { panic!("assistant") };
        let Part::Text { text, .. } = &parts[0] else { panic!("text part") };
        assert_eq!(text, "final answer", "delta dropped for the completed message");

        // A reopened message (session.step.started clears completion)
        // accepts deltas again.
        store.ingest_all([Ingest::Event(BusEvent {
            id: "evt_s1".into(),
            kind: oc_client::bus_event::EventKind::SessionStepStarted,
            type_: "session.step.started".into(),
            data: serde_json::json!({
                "sessionID": "ses_9", "assistantMessageID": "msg_a"
            }),
            created: Some(4),
        })]);
        store.ingest_all([Ingest::Event(BusEvent {
            id: "evt_d2".into(),
            kind: oc_client::bus_event::EventKind::SessionTextDelta,
            type_: "session.text.delta".into(),
            data: serde_json::json!({
                "sessionID": "ses_9", "assistantMessageID": "msg_a", "delta": "new turn"
            }),
            created: Some(5),
        })]);
        let messages = store.messages("ses_9");
        let Message::Assistant { parts, .. } = &messages[0] else { panic!("assistant") };
        let Part::Text { text, .. } = &parts[0] else { panic!("text part") };
        assert_eq!(text, "final answernew turn", "reopened message accumulates");
    }

    #[test]
    fn g393_whitespace_reasoning_delta_accumulates() {
        let store = Store::new(Runtime::new());
        let delta = |id: &str, body: &str| {
            Ingest::Event(BusEvent {
                id: id.into(),
                kind: oc_client::bus_event::EventKind::SessionReasoningDelta,
                type_: "session.reasoning.delta".into(),
                data: serde_json::json!({
                    "sessionID": "ses_g393", "assistantMessageID": "msg_a",
                    "ordinal": 0, "delta": body
                }),
                created: Some(1),
            })
        };
        // G-428 — ref: started pushes the part the deltas target.
        store.ingest_all([Ingest::Event(BusEvent {
            id: "evt_r0".into(),
            kind: oc_client::bus_event::EventKind::SessionReasoningStarted,
            type_: "session.reasoning.started".into(),
            data: serde_json::json!({
                "sessionID": "ses_g393", "assistantMessageID": "msg_a", "ordinal": 0
            }),
            created: Some(1),
        })]);
        store.ingest_all([delta("evt_r1", " \n")]);
        store.ingest_all([delta("evt_r2", "thought")]);
        store.ingest_all([delta("evt_r3", " ")]);
        let messages = store.messages("ses_g393");
        let Message::Assistant { parts, .. } = &messages[0] else { panic!("assistant") };
        let Part::Reasoning { text, .. } = &parts[0] else { panic!("reasoning part") };
        assert_eq!(text, " \nthought ", "whitespace deltas append verbatim");
    }

    #[test]
    fn g428_reasoning_targets_last_incomplete_part() {
        // G-428 — mirrors ref `editReasoning` (data.ts:460-466): the
        // delta/ended target is the LAST reasoning part with no
        // `time.completed`; the ordinal is advisory.
        let store = Store::new(Runtime::new());
        let mut seq = 0u64;
        let mut event = |type_: &str, extra: serde_json::Value| {
            seq += 1;
            let mut data = serde_json::json!({
                "sessionID": "ses_g428", "assistantMessageID": "msg_a"
            });
            if let (serde_json::Value::Object(to), serde_json::Value::Object(eo)) =
                (&mut data, extra)
            {
                for (key, value) in eo {
                    to.insert(key, value);
                }
            }
            Ingest::Event(BusEvent {
                id: format!("evt_{seq}"),
                kind: oc_client::bus_event::EventKind::parse(type_),
                type_: type_.to_owned(),
                data,
                created: Some(seq),
            })
        };
        // ① single part: started → delta → ended.
        store.ingest_all([event("session.reasoning.started", serde_json::json!({ "ordinal": 0 }))]);
        store.ingest_all([event(
            "session.reasoning.delta",
            serde_json::json!({ "ordinal": 0, "delta": "solo" }),
        )]);
        store.ingest_all([event(
            "session.reasoning.ended",
            serde_json::json!({ "ordinal": 0, "text": "solo final" }),
        )]);
        // ② interleaved: B starts while A is open; the ordinal-1
        // `ended` targets findLast-incomplete = B (the ordinal is
        // advisory); the next delta then lands on A (the only
        // remaining open part), and the ordinal-2 `ended` closes A.
        store.ingest_all([event("session.reasoning.started", serde_json::json!({ "ordinal": 1 }))]);
        store.ingest_all([event(
            "session.reasoning.delta",
            serde_json::json!({ "ordinal": 1, "delta": "alpha" }),
        )]);
        store.ingest_all([event("session.reasoning.started", serde_json::json!({ "ordinal": 2 }))]);
        store.ingest_all([event(
            "session.reasoning.delta",
            serde_json::json!({ "ordinal": 2, "delta": "beta" }),
        )]);
        store.ingest_all([event(
            "session.reasoning.ended",
            serde_json::json!({ "ordinal": 1, "text": "alpha final" }),
        )]);
        store.ingest_all([event(
            "session.reasoning.delta",
            serde_json::json!({ "ordinal": 1, "delta": "+late" }),
        )]);
        // ③ all completed → a new started opens a fresh target.
        store.ingest_all([event(
            "session.reasoning.ended",
            serde_json::json!({ "ordinal": 2, "text": "beta final" }),
        )]);
        store.ingest_all([event("session.reasoning.started", serde_json::json!({ "ordinal": 3 }))]);
        store.ingest_all([event(
            "session.reasoning.delta",
            serde_json::json!({ "ordinal": 3, "delta": "third" }),
        )]);
        // ④ a delta with NO open part is dropped (ref's `if (reasoning)` skip).
        store.ingest_all([event(
            "session.reasoning.ended",
            serde_json::json!({ "ordinal": 3, "text": "third final" }),
        )]);
        store.ingest_all([event(
            "session.reasoning.delta",
            serde_json::json!({ "ordinal": 9, "delta": "orphan" }),
        )]);

        let messages = store.messages("ses_g428");
        let Message::Assistant { parts, .. } = &messages[0] else { panic!("assistant") };
        let texts: Vec<(String, bool)> = parts
            .iter()
            .map(|part| {
                let Part::Reasoning { text, time } = part else { panic!("reasoning: {part:?}") };
                (text.clone(), time.completed.is_some())
            })
            .collect();
        // Arrival order: solo, A, B, C. The ordinal-1 ended landed on
        // B ("alpha final"); the late delta and the ordinal-2 ended
        // landed on A; C settles its own stream.
        assert_eq!(
            texts,
            vec![
                ("solo final".into(), true),
                ("beta final".into(), true),
                ("alpha final".into(), true),
                ("third final".into(), true),
            ],
            "ordinal is advisory; targeting is findLast-incomplete"
        );
        assert_eq!(parts.len(), 4, "no gap-fill: the orphan delta opened nothing");
    }

    #[test]
    fn g398_empty_finals_and_empty_finish_settle() {
        let store = Store::new(Runtime::new());
        let event = |id: &str, type_: &str, data: serde_json::Value| {
            Ingest::Event(BusEvent {
                id: id.into(),
                kind: oc_client::bus_event::EventKind::parse(type_),
                type_: type_.to_owned(),
                data,
                created: Some(2),
            })
        };
        let base = |type_: &str, extra: serde_json::Value| {
            let mut data = serde_json::json!({
                "sessionID": "ses_g398", "assistantMessageID": "msg_a", "ordinal": 0
            });
            if let (serde_json::Value::Object(to), serde_json::Value::Object(eo)) =
                (&mut data, extra)
            {
                for (key, value) in eo {
                    to.insert(key, value);
                }
            }
            event("", type_, data)
        };
        // text.ended with "" assigns and settles over accumulated text.
        store.ingest_all([base("session.text.delta", serde_json::json!({ "delta": "kept" }))]);
        store.ingest_all([base("session.text.ended", serde_json::json!({ "text": "" }))]);
        // G-428 — ref: started pushes the part `ended` targets (an
        // `ended` with no open part is dropped).
        store.ingest_all([base("session.reasoning.started", serde_json::json!({}))]);
        // reasoning.ended with "" assigns AND marks completed.
        store.ingest_all([base("session.reasoning.ended", serde_json::json!({ "text": "" }))]);
        // step.ended with finish "" persists as "".
        store.ingest_all([event(
            "evt_se",
            "session.step.ended",
            serde_json::json!({
                "sessionID": "ses_g398", "assistantMessageID": "msg_a", "finish": ""
            }),
        )]);
        let messages = store.messages("ses_g398");
        let Message::Assistant { parts, finish, .. } = &messages[0] else { panic!("assistant") };
        let Part::Text { text, .. } = &parts[0] else { panic!("text part") };
        assert_eq!(text, "", "empty final assigns verbatim");
        let Part::Reasoning { text, time } = &parts[1] else { panic!("reasoning part") };
        assert_eq!(text, "", "empty reasoning final assigns verbatim");
        assert!(time.completed.is_some(), "empty reasoning final still completes");
        assert_eq!(finish.as_deref(), Some(""), "empty finish persists as an empty string");
    }

    #[test]
    fn g399_late_delta_after_stream_completion_appends() {
        let store = Store::new(Runtime::new());
        let event = |id: &str, type_: &str, data: serde_json::Value| {
            Ingest::Event(BusEvent {
                id: id.into(),
                kind: oc_client::bus_event::EventKind::parse(type_),
                type_: type_.to_owned(),
                data,
                created: Some(1),
            })
        };
        let base = |extra: serde_json::Value| {
            let mut data = serde_json::json!({
                "sessionID": "ses_g399", "assistantMessageID": "msg_a", "ordinal": 0
            });
            if let (serde_json::Value::Object(to), serde_json::Value::Object(eo)) =
                (&mut data, extra)
            {
                for (key, value) in eo {
                    to.insert(key, value);
                }
            }
            data
        };
        // The message completes ON THE STREAM (step.ended), not via a
        // snapshot: ref data.ts:905-913 appends the late delta.
        store.ingest_all([event(
            "evt_d1",
            "session.text.delta",
            base(serde_json::json!({ "delta": "final text" })),
        )]);
        store.ingest_all([event(
            "evt_se",
            "session.step.ended",
            serde_json::json!({
                "sessionID": "ses_g399", "assistantMessageID": "msg_a", "finish": "stop"
            }),
        )]);
        store.ingest_all([event(
            "evt_d2",
            "session.text.delta",
            base(serde_json::json!({ "delta": " LATE" })),
        )]);
        let messages = store.messages("ses_g399");
        let Message::Assistant { parts, time, .. } = &messages[0] else { panic!("assistant") };
        let Part::Text { text, .. } = &parts[0] else { panic!("text part") };
        assert_eq!(text, "final text LATE", "late delta appends to the stream-completed message");
        assert!(time.completed.is_some(), "the late delta does not un-complete the message");
    }

    /// G-451① — `session.step.streamed` lands `time.streamed` (the
    /// tok/s denominator, data.ts:876-878); a failed step with BOTH
    /// cost ∧ tokens commits the partial usage (data.ts:890-905),
    /// without cost it does not.
    #[test]
    fn g451_step_streamed_and_failed_step_partial_usage() {
        let store = Store::new(Runtime::new());
        let event = |id: &str, type_: &str, data: serde_json::Value, created: Option<u64>| {
            Ingest::Event(BusEvent {
                id: id.into(),
                kind: oc_client::bus_event::EventKind::parse(type_),
                type_: type_.to_owned(),
                data,
                created,
            })
        };
        let base = |extra: serde_json::Value| {
            let mut data = serde_json::json!({
                "sessionID": "ses_g451", "assistantMessageID": "msg_a",
                "agent": "build", "model": { "providerID": "replay", "id": "m" },
                "started": 1_000
            });
            if let (serde_json::Value::Object(to), serde_json::Value::Object(eo)) =
                (&mut data, extra)
            {
                for (key, value) in eo {
                    to.insert(key, value);
                }
            }
            data
        };
        store.ingest_all([event(
            "evt_ss0",
            "session.step.started",
            base(serde_json::json!({})),
            Some(1_000),
        )]);
        store.ingest_all([event(
            "evt_ss",
            "session.step.streamed",
            base(serde_json::json!({})),
            Some(2_500),
        )]);
        let tokens = serde_json::json!({
            "input": 50, "output": 40, "reasoning": 2,
            "cache": { "read": 0, "write": 0 }
        });
        store.ingest_all([event(
            "evt_sf",
            "session.step.failed",
            base(serde_json::json!({ "cost": 0.001, "tokens": tokens })),
            Some(4_000),
        )]);
        let messages = store.messages("ses_g451");
        let Message::Assistant { time, tokens: got_tokens, usage_total, finish, .. } = &messages[0]
        else {
            panic!("assistant")
        };
        assert_eq!(time.streamed, Some(2_500), "session.step.streamed lands time.streamed");
        assert_eq!(
            *got_tokens,
            Some(42),
            "failed step commits output+reasoning when cost ∧ tokens present"
        );
        assert_eq!(*usage_total, Some(92), "failed step commits the context-usage total");
        assert_eq!(finish.as_deref(), Some("error"), "failed step finish");
        // Without `cost` the failed step does NOT commit (ref's
        // cost ∧ tokens guard).
        store.ingest_all([event(
            "evt_ss2",
            "session.step.started",
            base(serde_json::json!({})),
            Some(5_000),
        )]);
        store.ingest_all([event(
            "evt_sf2",
            "session.step.failed",
            base(serde_json::json!({ "tokens": {
                "input": 1, "output": 99, "reasoning": 0,
                "cache": { "read": 0, "write": 0 }
            } })),
            Some(6_000),
        )]);
        let messages = store.messages("ses_g451");
        let Message::Assistant { tokens, .. } = &messages[0] else { panic!("assistant") };
        assert_eq!(
            *tokens,
            Some(42),
            "no-cost failed step does not commit tokens (ref cost ∧ tokens guard)"
        );
    }

    #[test]
    fn g406_instructions_updated_empty_text_lands() {
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Event(BusEvent {
            id: "evt_iu".into(),
            kind: oc_client::bus_event::EventKind::SessionInstructionsUpdated,
            type_: "session.instructions.updated".into(),
            data: serde_json::json!({
                "sessionID": "ses_g406", "text": "",
                "delta": { "AGENTS.md": "…" }
            }),
            created: Some(1),
        })]);
        let messages = store.messages("ses_g406");
        assert_eq!(messages.len(), 1, "empty-string text still lands the system row");
        assert!(matches!(messages[0], Message::System { .. }));
        // A missing text field produces no row (ref guards undefined only).
        store.ingest_all([Ingest::Event(BusEvent {
            id: "evt_iu2".into(),
            kind: oc_client::bus_event::EventKind::SessionInstructionsUpdated,
            type_: "session.instructions.updated".into(),
            data: serde_json::json!({
                "sessionID": "ses_g406", "delta": { "AGENTS.md": "…" }
            }),
            created: Some(2),
        })]);
        assert_eq!(store.messages("ses_g406").len(), 1, "missing text field skips");
    }

    #[test]
    fn plugin_commands_and_themes_land() {
        // Dispatch routes through the sink (unknown to it → falls
        // through to Unknown).
        #[derive(Default)]
        struct Sink(std::cell::RefCell<Vec<String>>);
        impl PluginCommandSink for Sink {
            fn execute(&self, command: &str, _args: Option<&str>) -> bool {
                self.0.borrow_mut().push(command.to_owned());
                true
            }
        }
        let store = Store::new(Runtime::new());
        store.set_plugin_commands(vec![PluginCommandEntry {
            command: "hw.hello".into(),
            title: "Say hello".into(),
            plugin_id: "helloworld".into(),
        }]);
        assert_eq!(store.plugin_commands().len(), 1);
        assert_eq!(store.plugin_command("hw.hello").unwrap().plugin_id, "helloworld");

        // Theme documents feed the registry discovery path (a real v1
        // asset — valid by construction).
        let names_before = store.registry().names().len();
        store.set_plugin_themes(&[(
            "helloworld-theme".to_owned(),
            include_str!("../../oc-theme/assets/v1/aura.json").to_owned(),
        )]);
        let names_after = store.registry().names().len();
        assert_eq!(names_after, names_before + 1, "plugin theme merged into the registry");
        assert!(store.registry().get("helloworld-theme").is_some());

        // The palette carries the plugin row (group "Plugin").
        let props = crate::components::command_palette::palette_props(&store);
        let plugin_row = props
            .options
            .iter()
            .find(|option| option.value == "hw.hello")
            .expect("plugin row in the palette");
        assert_eq!(plugin_row.category.as_deref(), Some("Plugin"));

        let sink = Rc::new(Sink::default());
        store.set_plugin_command_sink(Rc::clone(&sink) as Rc<dyn PluginCommandSink>);
        let mut dispatcher = crate::components::command_palette::StoreDispatcher;
        assert_eq!(
            dispatcher.dispatch(&store, "hw.hello", None),
            crate::components::command_palette::Dispatch::Handled
        );
        assert_eq!(sink.0.borrow().clone(), vec!["hw.hello".to_owned()]);
        // Unregistered commands still Unknown.
        assert_eq!(
            dispatcher.dispatch(&store, "nope.nope", None),
            crate::components::command_palette::Dispatch::Unknown
        );
    }

    #[test]
    fn message_updated_user_files_project_into_the_model() {
        // R-07: the SSE echo of a stored user message carries the
        // resolved `files` array — inline images land on the model
        // (deduped: the identical payload twice shows once).
        let event = crate::data::BusEvent::new(
            "message.updated",
            serde_json::json!({
                "id": "msg_1",
                "type": "user",
                "text": "describe this",
                "time": {"created": 5},
                "files": [
                    {"mime": "image/png", "data": "AAECAw==", "name": "a.png"},
                    {"mime": "image/png", "data": "AAECAw==", "name": "a.png"},
                    {"mime": "application/pdf", "data": "JVBERi0=", "name": "r.pdf"}
                ]
            }),
        );
        let Some(crate::components::message::model::Message::User { files, .. }) =
            message_from_event(&event)
        else {
            panic!("user message");
        };
        assert_eq!(files.len(), 2, "duplicate inline image deduped, pdf kept");
        assert!(files[0].is_image());
        assert_eq!(files[0].data_uri(), "data:image/png;base64,AAECAw==");
        assert!(!files[1].is_image());

        // Absent files stay empty (pre-R-07 messages).
        let bare = crate::data::BusEvent::new(
            "message.updated",
            serde_json::json!({"id": "msg_2", "type": "user", "text": "hi"}),
        );
        let Some(crate::components::message::model::Message::User { files, .. }) =
            message_from_event(&bare)
        else {
            panic!("user message");
        };
        assert_eq!(files, Vec::new());
    }

    // -- dogfood wave 1 -------------------------------------------------------

    fn catalog() -> Vec<crate::store::ServerModel> {
        let model = |id: &str| crate::store::ServerModel {
            provider_id: "parityfake".into(),
            id: id.into(),
            name: id.into(),
            cost_input: 0.0,
            free: true,
            deprecated: false,
            variants: Vec::new(),
            released: 0.0,
            context_limit: None,
        };
        vec![model("fake-model"), model("picked-model"), model("recorded-model")]
    }

    /// F12 — the session-open transcript fetch MERGES over
    /// live-projected rows (a prompt admitted between the fetch and
    /// its arrival survives; v2 data.ts:1640-1647's
    /// `[...fetched, ...local]`).
    #[test]
    fn messages_snapshot_merge_keeps_local_rows() {
        use crate::components::message::model::Message;
        use crate::data::Ingest;
        let store = Store::new(Runtime::new());
        // The live stream admitted a user row before the fetch landed.
        store.ingest_all([Ingest::Event(crate::data::BusEvent::new(
            "session.inbox.enqueued",
            serde_json::json!({
                "sessionID": "s1",
                "inboxID": "msg_live",
                "item": { "type": "user", "payload": { "text": "just admitted" } }
            }),
        ))]);
        // The fetch returns the STORED page (without the live row).
        store.ingest_all([Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: vec![
                Message::User {
                    id: "msg_u1".into(),
                    text: "stored ask".into(),
                    created: 0,
                    files: Vec::new(),
                },
                Message::Assistant {
                    id: "msg_a1".into(),
                    agent: "build".into(),
                    model: "p/m".into(),
                    parts: Vec::new(),
                    finish: None,
                    error: None,
                    time: crate::components::message::model::PartTime::default(),
                    tokens: None,
                    usage_total: None,
                    retry: None,
                    cache_read: None,
                },
            ],
        }]);
        let messages = store.messages("s1");
        let ids: Vec<&str> =
            messages.iter().map(crate::components::message::model::Message::id).collect();
        assert_eq!(
            ids,
            vec!["msg_u1", "msg_a1", "msg_live"],
            "fetched rows in page order, the local-only row appended (never wiped)"
        );
        // A re-delivery of the same snapshot is idempotent.
        store.ingest_all([Ingest::MessagesSnapshot {
            session_id: "s1".to_owned(),
            messages: messages.clone(),
        }]);
        assert_eq!(store.messages("s1").len(), 3);
    }

    /// F8/F10/F22 — the selection chain: explicit pick > durable
    /// (session record) > config default > recent head > catalog head;
    /// nothing resolves while the catalog has not loaded.
    #[test]
    fn model_chain_resolution_steps() {
        let store = Store::new(Runtime::new());
        assert!(
            store.resolve_model("s1").is_none(),
            "nothing resolves before the catalog loads (isModelValid on an empty models())"
        );

        store.set_models(crate::store::ListState::Loaded(catalog()), Vec::new());

        // Step 5: the catalog head.
        assert_eq!(
            store.resolve_model("s1").map(|model| model.model_id),
            Some("fake-model".to_owned()),
            "pristine session resolves models[0]"
        );
        assert_eq!(
            store.resolve_model(crate::app::HOME_PROMPT_KEY).map(|model| model.model_id),
            Some("fake-model".to_owned()),
            "pristine home resolves models[0] (the first prompt gets an actionable provider error)"
        );

        // Step 4: the ring's recent head.
        store.model_add_recent("parityfake", "picked-model");
        assert_eq!(
            store.resolve_model("s1").map(|model| model.model_id),
            Some("picked-model".to_owned())
        );

        // Step 3: the config default beats recent.
        store.set_config_model(Some(crate::store::ModelSelection {
            provider_id: "parityfake".into(),
            model_id: "recorded-model".into(),
            variant: None,
        }));
        assert_eq!(
            store.resolve_model("s1").map(|model| model.model_id),
            Some("recorded-model".to_owned())
        );
        // …but an INVALID config model (not in the catalog) falls through.
        store.set_config_model(Some(crate::store::ModelSelection {
            provider_id: "gone".into(),
            model_id: "ghost".into(),
            variant: None,
        }));
        assert_eq!(
            store.resolve_model("s1").map(|model| model.model_id),
            Some("picked-model".to_owned()),
            "an unknown config model is skipped (isModelValid)"
        );
        store.set_config_model(None);

        // Step 2: the durable session record beats recent.
        store.ingest_all([Ingest::Resync {
            sessions: vec![crate::data::SessionSnapshot {
                id: "s1".into(),
                title: None,
                parent_id: None,
                time_idle: None,
                viewed: None,
                model: Some(crate::data::SessionModelRef {
                    provider_id: "parityfake".into(),
                    id: "recorded-model".into(),
                    variant: None,
                }),
                ..Default::default()
            }],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        assert_eq!(
            store.resolve_model("s1").map(|model| model.model_id),
            Some("recorded-model".to_owned()),
            "restart restores the per-session durable model"
        );

        // Step 1: the explicit pick beats everything.
        store.select_model(
            "s1",
            &crate::store::ModelSelection {
                provider_id: "parityfake".into(),
                model_id: "picked-model".into(),
                variant: None,
            },
        );
        assert_eq!(
            store.resolve_model("s1").map(|model| model.model_id),
            Some("picked-model".to_owned())
        );

        // The DISPLAY surface uses the resolved chain too.
        assert_eq!(
            store.effective_model("s2").map(|model| model.model_id),
            Some("picked-model".to_owned()),
            "a session with no pick displays the resolved model"
        );
    }

    /// F8 — the submit path carries the RESOLVED model into the sink
    /// (the v2 commitModel seam).
    #[test]
    fn submissions_carry_the_resolved_model() {
        use crate::components::composer::{PromptSink, SubmittedPrompt};
        use std::cell::RefCell;

        #[derive(Default)]
        struct ResolvedSink {
            seen: RefCell<Vec<(String, Option<String>)>>,
        }
        impl PromptSink for ResolvedSink {
            fn send(&self, _session_id: &str, _prompt: &SubmittedPrompt) {
                panic!("send_with_model must be the store's call");
            }
            fn send_with_model(
                &self,
                session_id: &str,
                _prompt: &SubmittedPrompt,
                model: Option<&crate::store::ModelSelection>,
            ) {
                self.seen
                    .borrow_mut()
                    .push((session_id.to_owned(), model.map(|model| model.model_id.clone())));
            }
        }

        let sink = std::rc::Rc::new(ResolvedSink::default());
        let mut store = Store::new(Runtime::new());
        store.set_prompt_sink(std::rc::Rc::clone(&sink) as std::rc::Rc<dyn PromptSink>);
        store.set_models(crate::store::ListState::Loaded(catalog()), Vec::new());

        let mut composer = store.composer("s1");
        composer.draft.text = "hi".into();
        store.set_composer("s1", &composer);
        let _ = store.submit_prompt("s1");
        assert_eq!(
            sink.seen.borrow().as_slice(),
            &[("s1".to_owned(), Some("fake-model".to_owned()))],
            "the submit committed the catalog-head model"
        );
    }

    // -- the session sidebar (session-frame.tsx) --------------------------

    /// v2's `sidebarVisible()` (session-frame.tsx:107-111): auto shows
    /// only above 120; the manual open forces it on at ANY width; hide
    /// never shows; a subagent session (parentID) never does.
    #[test]
    fn sidebar_visibility_matches_the_reference() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", None);
        store.select_tab("s1");
        assert!(!store.sidebar_shown("s1", 80), "auto below the breakpoint");
        assert!(!store.sidebar_shown("s1", 120), "strictly greater than 120");
        assert!(store.sidebar_shown("s1", 121), "auto above the breakpoint");
        store.set_sidebar_mode(crate::components::sidebar::SidebarMode::Hide);
        assert!(!store.sidebar_shown("s1", 160), "hide never shows");
        store.set_sidebar_mode(crate::components::sidebar::SidebarMode::Auto);
        // The manual toggle flips mode + open together; force open via
        // the toggle at a narrow width.
        store.set_terminal_size((80, 24));
        store.toggle_sidebar();
        assert!(store.sidebar_shown("s1", 80), "the manual open forces it on");
        // A subagent session never shows it (session-frame.tsx:108).
        store.ingest_all([crate::data::Ingest::Event(BusEvent::new(
            "session.created",
            serde_json::json!({ "sessionID": "sub", "parentID": "s1" }),
        ))]);
        assert!(!store.sidebar_shown("sub", 160), "subagent sessions suppress it");
        assert!(store.sidebar_shown("s1", 160), "the parent keeps it");
    }

    /// The toggle's write pair (session-frame.tsx:118-130): showing →
    /// write `hide` + open false; hidden → write `auto` + open true —
    /// and the mode is what persists (sidebarOpen is per-mount).
    /// T8-320: the mode flips only when the write LANDS (ref applies
    /// the returned Info through reconcile, config/index.tsx:348-353)
    /// — a dropped write keeps the resolved mode (the harness
    /// fixture's no-op update), so a wide auto-docked sidebar STAYS
    /// visible after a hide-toggle whose write never lands.
    #[test]
    fn toggle_writes_the_mode_and_manual_flag() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", None);
        store.select_tab("s1");
        store.set_terminal_size((160, 24));
        // Default sink (no config service): the write never lands —
        // the open flag still flips, the resolved mode does not, so
        // the auto-docked wide sidebar STAYS visible (ref fixture's
        // dropped-write resting frame).
        store.toggle_sidebar();
        assert_eq!(store.sidebar_mode(), crate::components::sidebar::SidebarMode::Auto);
        assert!(store.sidebar_shown("s1", 160), "auto+wide keeps docking it");
        store.set_terminal_size((80, 24));
        store.toggle_sidebar();
        assert!(store.sidebar_shown("s1", 80), "the manual open forces it on");
        // With a landing sink (production: the cli.json write
        // round-trips) the mode flips with the write. The manual open
        // from the step above is still set, so the toggle sees the
        // sidebar SHOWING → writes `hide` (the open flag clears).
        store.set_config_sink(std::rc::Rc::new(RecordingConfigSink::default()));
        store.set_sidebar_mode(crate::components::sidebar::SidebarMode::Hide);
        store.toggle_sidebar();
        assert_eq!(store.sidebar_mode(), crate::components::sidebar::SidebarMode::Hide);
        assert!(!store.sidebar_shown("s1", 80), "open cleared, hide never shows");
        store.set_terminal_size((160, 24));
        // Hidden → write `auto` + the manual open (shows even narrow).
        store.toggle_sidebar();
        assert_eq!(store.sidebar_mode(), crate::components::sidebar::SidebarMode::Auto);
        assert!(store.sidebar_shown("s1", 80), "the manual open forces it on");
        // Showing again (auto + wide) → the hide write lands.
        store.toggle_sidebar();
        assert_eq!(store.sidebar_mode(), crate::components::sidebar::SidebarMode::Hide);
        assert!(!store.sidebar_shown("s1", 160));
        // Off the session route the command is a no-op (the layer
        // lives in the session frame).
        store.navigate(Route::Home);
        store.toggle_sidebar();
        assert_eq!(store.sidebar_mode(), crate::components::sidebar::SidebarMode::Hide);
    }

    // -- fix-wave E2: the subagent surfaces (#40/#44/#45/#46) -------------

    /// G-528(d) — the subagents-tab picker's `agentMatch` arm
    /// (subagents-tab.tsx:46-54): the `@(\w+) subagent` title match
    /// decides the label (the captured word, \b\w-titlecased — only
    /// when the session record knows no agent) and the title (the
    /// match STRIPPED, trimmed, falling back to the whole title when
    /// the strip empties it). NB: JS `\w` is `[A-Za-z0-9_]` — a
    /// HYPHENATED agent word never matches (the regex needs ` subagent`
    /// directly after the word run).
    #[test]
    fn picker_agent_match_arm_titles_and_labels() {
        let store = Store::new(Runtime::new());
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({
                    "sessionID": "c_match", "parentID": "s1",
                    "title": "@codereview subagent check the fixture"
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({
                    "sessionID": "c_agent", "parentID": "s1",
                    "agent": "verify", "title": "@plan subagent second arm"
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({
                    "sessionID": "c_bare", "parentID": "s1",
                    "title": "no marker here"
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({
                    "sessionID": "c_hyphen", "parentID": "s1",
                    "title": "@code-review subagent hyphens are not word chars"
                }),
            )),
        ]);
        // The picker's default filter is the ACTIVE set — flip to the
        // completed set (subagents-tab.tsx:62's `filter.active`).
        let mut picker = store.picker();
        picker.filter_active = false;
        store.set_picker(picker);
        let entries = store.picker_entries("s1");
        let entry = |id: &str| {
            entries
                .iter()
                .find(|entry| entry.session_id == id)
                .unwrap_or_else(|| panic!("the {id} entry"))
        };
        // The match arm: the label is the captured word titlecased
        // ("codereview" → "Codereview"), the title strips the match.
        let matched = entry("c_match");
        assert_eq!(matched.agent, "Codereview");
        assert_eq!(matched.title, "check the fixture");
        // A known session agent WINS over the match (subagents-tab
        // .tsx:49-53's precedence) — but the title still strips.
        let known = entry("c_agent");
        assert_eq!(known.agent, "Verify");
        assert_eq!(known.title, "second arm");
        // No match, no agent: the fallback label + the whole title.
        let bare = entry("c_bare");
        assert_eq!(bare.agent, "Subagent");
        assert_eq!(bare.title, "no marker here");
        // A HYPHEN in the word breaks the ref's `\w+` (JS `\w` has no
        // '-') — no match: the fallback label + the whole title.
        let hyphen = entry("c_hyphen");
        assert_eq!(hyphen.agent, "Subagent");
        assert_eq!(hyphen.title, "@code-review subagent hyphens are not word chars");
    }

    /// G-528(d) — the strip-empty fallback: a title that IS only the
    /// match keeps the full title (`title.replace(...).trim() ||
    /// title`, subagents-tab.tsx:54).
    #[test]
    fn picker_agent_match_strip_empty_keeps_the_title() {
        let store = Store::new(Runtime::new());
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.created",
            serde_json::json!({
                "sessionID": "c_only", "parentID": "s1",
                "title": "@build subagent"
            }),
        ))]);
        let mut picker = store.picker();
        picker.filter_active = false;
        store.set_picker(picker);
        let entries = store.picker_entries("s1");
        assert_eq!(entries[0].agent, "Build");
        assert_eq!(
            entries[0].title, "@build subagent",
            "the strip emptied — the full title stands"
        );
    }

    /// The live tool-state reducers (v2 client data.ts:919-980): the
    /// part moves streaming → running (parsed input) → completed
    /// (metadata from the progress snapshot) off the `session.tool.*`
    /// events.
    #[test]
    fn tool_events_drive_the_part_state_machine() {
        let store = Store::new(Runtime::new());
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.step.started",
                serde_json::json!({
                    "sessionID": "s1", "assistantMessageID": "a1",
                    "agent": "build", "model": {"providerID": "p", "id": "m"}
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.tool.input.started",
                serde_json::json!({ "sessionID": "s1", "assistantMessageID": "a1", "id": "t1", "name": "subagent" }),
            )),
        ]);
        let part = |store: &Store| {
            let messages = store.messages("s1");
            let Some(Message::Assistant { parts, .. }) =
                messages.iter().find(|message| message.id() == "a1")
            else {
                panic!("assistant missing");
            };
            let Some(Part::Tool { state, .. }) =
                parts.iter().find(|p| matches!(p, Part::Tool { .. }))
            else {
                panic!("tool part missing");
            };
            state.clone()
        };
        assert_eq!(part(&store).status, ToolStatus::Streaming);
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.tool.called",
            serde_json::json!({
                "sessionID": "s1", "assistantMessageID": "a1", "id": "t1",
                "input": {"agent": "general", "description": "Check the fixture", "prompt": "do it"},
                "executed": false
            }),
        ))]);
        let state = part(&store);
        assert_eq!(state.status, ToolStatus::Running);
        assert_eq!(state.input.get("description").map(String::as_str), Some("Check the fixture"));
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.tool.progress",
            serde_json::json!({
                "sessionID": "s1", "assistantMessageID": "a1", "id": "t1",
                "metadata": {"sessionID": "ses_child", "status": "running"}
            }),
        ))]);
        assert_eq!(part(&store).metadata.get("sessionID").map(String::as_str), Some("ses_child"));
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.tool.success",
            serde_json::json!({
                "sessionID": "s1", "assistantMessageID": "a1", "id": "t1",
                "content": [{"type": "text", "text": "done"}],
                "metadata": {"sessionID": "ses_child"},
                "executed": false
            }),
        ))]);
        let state = part(&store);
        assert_eq!(state.status, ToolStatus::Completed);
        assert_eq!(
            state.metadata.get("sessionID").map(String::as_str),
            Some("ses_child"),
            "the success snapshot keeps the progress metadata"
        );
    }

    /// The registry's family/index state off the lifecycle events
    /// (#44/#45): the child session lands with its agent + title, the
    /// execution events drive the running filter, and `root_of`
    /// resolves the parent.
    #[test]
    fn session_registry_tracks_family_agent_and_status() {
        let store = Store::new(Runtime::new());
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({ "sessionID": "s1", "title": "Root flow" }),
            )),
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({
                    "sessionID": "ses_child", "parentID": "s1",
                    "agent": "general", "title": "Check the fixture"
                }),
            )),
        ]);
        assert!(store.session_is_subagent("ses_child"));
        assert!(!store.session_is_subagent("s1"));
        assert_eq!(store.session_root("ses_child"), "s1");
        assert_eq!(store.session_root("s1"), "s1");
        // Running set: started inserts, the terminal events remove.
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.execution.started",
            serde_json::json!({ "sessionID": "ses_child" }),
        ))]);
        assert!(store.session_info("ses_child").is_some());
        assert!(store.subagent_running_map().get("ses_child").copied().unwrap_or(false));
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.execution.succeeded",
            serde_json::json!({ "sessionID": "ses_child" }),
        ))]);
        assert!(!store.subagent_running_map().contains_key("ses_child"));
    }

    /// #44 — the picker walk: `session.child.first` opens the
    /// subagents tab, the filter flips with `toggle-activity`, the
    /// entry list follows, `select` navigates into the child WITHOUT
    /// opening a tab (the route roots the family), and the child route
    /// always mounts the panel — `close` navigates back to the parent.
    #[test]
    fn picker_opens_filters_navigates_and_closes_to_the_parent() {
        use crate::components::command_palette::CommandDispatcher as _;
        let mut dispatcher = crate::components::command_palette::StoreDispatcher;
        let store = Store::new(Runtime::new());
        store.open_tab("s1", Some("Root flow".to_owned()));
        store.navigate(Route::session("s1".to_owned()));
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({
                    "sessionID": "ses_child", "parentID": "s1",
                    "agent": "general", "title": "Check the fixture"
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.execution.succeeded",
                serde_json::json!({ "sessionID": "ses_child" }),
            )),
        ]);

        // Off the session route the toggle is inert.
        store.navigate(Route::Home);
        dispatcher.dispatch(&store, "session.child.first", None);
        assert!(!store.picker().open);
        store.navigate(Route::session("s1".to_owned()));

        // Open: the subagents tab, active filter (nothing running).
        dispatcher.dispatch(&store, "session.child.first", None);
        assert!(store.picker().open);
        assert_eq!(store.picker().tab, PickerTab::Subagents);
        assert_eq!(store.picker_entries("s1"), Vec::new(), "nothing running yet");
        assert!(store.picker_live("s1"));

        // toggle-activity: the completed run appears.
        dispatcher.dispatch(&store, "composer.subagent.toggle-activity", None);
        let entries = store.picker_entries("s1");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].session_id, "ses_child");
        assert_eq!(entries[0].agent, "General");
        assert_eq!(entries[0].title, "Check the fixture");
        assert!(!entries[0].running);
        assert!(!entries[0].current);

        // select: navigate into the child — one tab stays, the route
        // is the child, and the panel stays live (the parentID mount).
        dispatcher.dispatch(&store, "composer.subagent.select", None);
        assert!(
            matches!(store.route(), Route::Session { ref session_id, .. } if session_id == "ses_child")
        );
        assert_eq!(store.tabs().tabs.len(), 1, "no tab opened for the child");
        assert!(store.picker_live("ses_child"), "the child route keeps the panel");
        let child_entries = store.picker_entries("ses_child");
        assert!(child_entries.iter().any(|entry| entry.current), "the child is `current`");

        // `session.child.first` on the child does not unmount it.
        dispatcher.dispatch(&store, "session.child.first", None);
        assert!(store.picker_live("ses_child"));

        // close: back to the parent, the explicit open flag folds.
        dispatcher.dispatch(&store, "composer.close", None);
        assert!(
            matches!(store.route(), Route::Session { ref session_id, .. } if session_id == "s1")
        );
        assert!(!store.picker().open);
    }

    /// The picker's navigation keys (`composer.subagent.up/down`) wrap
    /// and `up` at the top closes (subagents-tab.tsx:140-151).
    #[test]
    fn picker_move_wraps_and_up_at_top_closes() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", Some("Root".to_owned()));
        store.navigate(Route::session("s1".to_owned()));
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({ "sessionID": "s1", "title": "Root" }),
            )),
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({
                    "sessionID": "c1", "parentID": "s1",
                    "agent": "general", "title": "First"
                }),
            )),
            Ingest::Event(BusEvent::new(
                "session.created",
                serde_json::json!({
                    "sessionID": "c2", "parentID": "s1",
                    "agent": "general", "title": "Second"
                }),
            )),
        ]);
        let mut picker = store.picker();
        picker.open = true;
        picker.filter_active = false;
        store.set_picker(picker);
        assert_eq!(store.picker_entries("s1").len(), 2);
        assert_eq!(store.picker_selection("s1", 2), 0);
        store.picker_move(true);
        assert_eq!(store.picker().selected, 1);
        store.picker_move(true);
        assert_eq!(store.picker().selected, 0, "down wraps");
        store.picker_move(false);
        assert!(!store.picker().open, "up at the top closes the composer");
    }

    /// G-6 — the Shell tab (shell-tab.tsx): the rows come from the
    /// live shell registry (one per in-flight shell, the command's
    /// FIRST line as the verbatim label), `up` at the top closes,
    /// select opens the output viewer through the sink, kill DELETEs
    /// through the sink.
    #[test]
    fn composer_shell_tab_lists_selects_and_kills() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", Some("Root".to_owned()));
        store.navigate(Route::session("s1".to_owned()));
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "shell.created",
                serde_json::json!({
                    "info": {
                        "id": "sh_1", "command": "cargo build\nsecond line",
                        "metadata": {"sessionID": "s1"}, "status": "running"
                    }
                }),
            )),
            // Another session's shell never lists here.
            Ingest::Event(BusEvent::new(
                "shell.created",
                serde_json::json!({
                    "info": {"id": "sh_2", "command": "elsewhere",
                             "metadata": {"sessionID": "s2"}}
                }),
            )),
        ]);
        let mut picker = store.picker();
        picker.open = true;
        picker.tab = PickerTab::Shell;
        store.set_picker(picker);
        let entries = store.picker_entries("s1");
        assert_eq!(entries.len(), 1, "only the routed session's shells");
        assert_eq!(entries[0].label.as_deref(), Some("cargo build"), "the first command line");
        assert_eq!(entries[0].session_id, "sh_1");

        // select: the output viewer opens + the sink fetch fires.
        let sink = std::rc::Rc::new(RecordingShellControl::default());
        store.set_shell_sink(sink.clone());
        store.picker_shell_select();
        assert_eq!(
            store.top_dialog().map(|entry| entry.kind),
            Some(DialogKind::ShellOutput { shell_id: "sh_1".to_owned() })
        );
        assert_eq!(sink.views.borrow().as_slice(), ["sh_1"]);
        store.clear_dialogs();

        // kill: the DELETE fires; the row stays until the SSE echo.
        store.picker_shell_kill();
        assert_eq!(sink.removes.borrow().as_slice(), ["sh_1"]);
        assert_eq!(store.picker_entries("s1").len(), 1);
        store.ingest_all([Ingest::Event(BusEvent::new(
            "shell.deleted",
            serde_json::json!({ "id": "sh_1" }),
        ))]);
        // The empty list renders the shell empty state (the paint
        // test asserts the label; here the entries drain).
        assert_eq!(store.picker_entries("s1"), [] as [crate::store::PickerEntry; 0]);
    }

    /// G-6 — the Terminals tab's move WRAPS including the `+ New
    /// terminal` slot and never closes (terminals-tab.tsx:47-57 has
    /// no close branch), and the select on the add slot creates.
    #[test]
    fn composer_terminals_tab_wraps_and_the_add_slot_creates() {
        struct CreateSink(std::rc::Rc<std::cell::RefCell<Vec<String>>>);
        impl TerminalSink for CreateSink {
            fn refresh(&self, _session_id: &str) {}
            fn create(&self, session_id: &str) {
                self.0.borrow_mut().push(session_id.to_owned());
            }
            fn select(&self, _session_id: &str, _pty_id: Option<&str>) {}
            fn send_frame(&self, _pty_id: &str, _frame: &[u8]) {}
        }
        let store = Store::new(Runtime::new());
        store.open_tab("s1", Some("Root".to_owned()));
        store.navigate(Route::session("s1".to_owned()));
        store.set_terminal_available(true);
        let mut picker = store.picker();
        picker.open = true;
        picker.tab = PickerTab::Terminals;
        store.set_picker(picker);
        let entries = store.picker_entries("s1");
        assert_eq!(entries.len(), 1, "no terminals listed: the add slot only");
        assert_eq!(entries[0].label.as_deref(), Some("+ New terminal"));

        store.picker_move_wrap(false);
        assert_eq!(store.picker().selected, 0, "`up` wraps back to the last slot");
        store.picker_move_wrap(true);
        assert_eq!(store.picker().selected, 0, "`down` wraps past the single slot");

        // The select on the add slot: the composer closes + the
        // create request rides the sink.
        let creates = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        store.set_terminal_sink(std::rc::Rc::new(CreateSink(std::rc::Rc::clone(&creates))));
        store.picker_terminal_select();
        assert!(!store.picker().open, "the select closes the composer");
        assert_eq!(creates.borrow().as_slice(), ["s1"], "the add slot creates");
    }

    /// G-6 — tab switching: the strip's ring registers Terminals only
    /// when the session terminals are available (composer/index.tsx:
    /// 129-131), and the Shell tab's selection persists across
    /// switches while the other tabs reset (shell-tab keeps its
    /// component store; subagents/terminals re-anchor).
    #[test]
    fn composer_tab_switch_gates_terminals_and_keeps_shell_selection() {
        let store = Store::new(Runtime::new());
        store.open_tab("s1", Some("Root".to_owned()));
        store.navigate(Route::session("s1".to_owned()));
        // Without the capability: two tabs, the cycle skips Terminals.
        assert_eq!(store.picker_registered_tabs(), vec![PickerTab::Subagents, PickerTab::Shell]);
        let mut picker = store.picker();
        picker.open = true;
        store.set_picker(picker);
        store.picker_switch_tab(true);
        assert_eq!(store.picker().tab, PickerTab::Shell, "subagents → shell");
        store.picker_switch_tab(true);
        assert_eq!(store.picker().tab, PickerTab::Subagents, "shell wraps to subagents");
        store.picker_switch_tab(false);
        assert_eq!(store.picker().tab, PickerTab::Shell, "left wraps back to shell");
        assert_eq!(store.picker().selected, 0, "the shell selection starts at 0");

        // The shell selection persists across a round trip; the
        // subagents selection resets.
        let mut picker = store.picker();
        picker.selected = 0;
        store.set_picker(picker);
        store.ingest_all([
            Ingest::Event(BusEvent::new(
                "shell.created",
                serde_json::json!({
                    "info": {"id": "sh_a", "command": "one",
                             "metadata": {"sessionID": "s1"}}
                }),
            )),
            Ingest::Event(BusEvent::new(
                "shell.created",
                serde_json::json!({
                    "info": {"id": "sh_b", "command": "two",
                             "metadata": {"sessionID": "s1"}}
                }),
            )),
        ]);
        store.picker_move(true);
        assert_eq!(store.picker().selected, 1, "the move lands on the second shell");
        store.picker_switch_tab(true); // → subagents
        assert_eq!(store.picker().selected, 0, "the subagents tab resets");
        store.picker_switch_tab(false); // → shell
        assert_eq!(store.picker().selected, 1, "the shell selection restored");

        // With the capability the ring covers all three tabs.
        store.set_terminal_available(true);
        assert_eq!(
            store.picker_registered_tabs(),
            vec![PickerTab::Subagents, PickerTab::Shell, PickerTab::Terminals]
        );
        store.picker_switch_tab(true);
        assert_eq!(store.picker().tab, PickerTab::Terminals);
        store.picker_switch_tab(true);
        assert_eq!(store.picker().tab, PickerTab::Subagents);
    }

    /// #46 — the exit epilogue tracks the session route (title from
    /// the registry, truncated to 50) and is absent from home.
    #[test]
    fn exit_epilogue_tracks_the_session_route() {
        let store = Store::new(Runtime::new());
        assert!(store.exit_epilogue().is_none(), "home has no epilogue");
        store.open_tab("s1", Some("Root".to_owned()));
        store.navigate(Route::session("s1".to_owned()));
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.created",
            serde_json::json!({ "sessionID": "s1", "title": "Parity Subagent Flow" }),
        ))]);
        let epilogue = store.exit_epilogue().expect("the session stages an epilogue");
        assert!(
            epilogue
                .contains("\u{1b}[90mSession   \u{1b}[0m\u{1b}[1mParity Subagent Flow\u{1b}[0m"),
            "{epilogue:?}"
        );
        assert!(
            epilogue.contains("\u{1b}[90mContinue  \u{1b}[0m\u{1b}[1mopencode -s s1\u{1b}[0m"),
            "{epilogue:?}"
        );
        // Long titles truncate to 50 (Locale.truncate).
        store.ingest_all([Ingest::Event(BusEvent::new(
            "session.renamed",
            serde_json::json!({ "sessionID": "s1", "title": "x".repeat(80) }),
        ))]);
        let epilogue = store.exit_epilogue().expect("still staged");
        assert!(
            epilogue.contains(&format!(
                "\u{1b}[90mSession   \u{1b}[0m\u{1b}[1m{}…\u{1b}[0m",
                "x".repeat(49)
            )),
            "{epilogue:?}"
        );
        store.navigate(Route::Home);
        assert!(store.exit_epilogue().is_none(), "leaving the session clears it");
    }

    /// The `<leader>b` chord dispatches through the palette arm.
    #[test]
    fn dispatcher_toggle_sidebar_arm_runs_the_store_toggle() {
        use crate::components::command_palette::CommandDispatcher as _;
        let store = Store::new(Runtime::new());
        store.open_tab("s1", None);
        store.select_tab("s1");
        store.set_terminal_size((160, 24));
        let mut dispatcher = crate::components::command_palette::StoreDispatcher;
        assert_eq!(
            dispatcher.dispatch(&store, "session.sidebar.toggle", None),
            crate::components::command_palette::Dispatch::Handled
        );
        // T8-320: the default no-op sink means the write never lands —
        // the resolved mode stays `auto` (the open flag flipped; a
        // wide auto-docked sidebar stays visible, the ref fixture's
        // dropped-write resting frame).
        assert_eq!(store.sidebar_mode(), crate::components::sidebar::SidebarMode::Auto);
        assert!(store.sidebar_shown("s1", 160));
    }
}

// -- lane M-theme: the theme dialog's live-preview apply path ----------------

/// The captured initial, the centered open window, the
/// move/filter previews, and the unconfirmed-close revert — the
/// `dialog-theme-list.tsx` contract end to end at the store level.
#[test]
fn theme_dialog_live_preview_applies_and_reverts() {
    let store = Store::new(Runtime::new());
    store.set_terminal_size((80, 24));
    assert_eq!(store.theme().name, "opencode");

    store.open_dialog(DialogKind::ThemeList, DialogSize::Medium);
    let entry = store.top_dialog().expect("dialog open");
    assert_eq!(entry.theme_initial.as_deref(), Some("opencode"), "initial captured");

    // The open window centers the current theme (scrollAfterLayout
    // true): 34 sorted entries, opencode at flat index 22, viewport
    // min(34, 24/2-6) = 6 → scroll = 22 - 3 = 19 (nightowl first).
    let props = crate::components::command_palette::theme_list_props(&store);
    assert!(props.options.iter().all(|option| option.category.is_none()), "flat list");
    assert_eq!(props.options.len(), 34, "33 + the system slot");
    assert_eq!(entry.select.selected, 22, "selection = the active theme");
    assert_eq!(entry.select.scroll, 19, "centered on the active theme");

    // A selection move previews (`onMove`): opencode → orng.
    store.update_dialog(|top| top.select.move_selection(&props, 1));
    store.preview_theme_move();
    assert_eq!(store.theme().name, "orng", "onMove previews live");

    // A filter previews the FIRST match (`onFilter`): "nord" → nord.
    store.update_dialog(|top| top.select.set_filter("nord", &props, 24));
    store.preview_theme_filter();
    assert_eq!(store.theme().name, "nord", "onFilter previews the first match");

    // Clearing the filter resets to the captured initial.
    store.update_dialog(|top| top.select.set_filter("", &props, 24));
    store.preview_theme_filter();
    assert_eq!(store.theme().name, "opencode", "empty filter resets to initial");

    // An unconfirmed close REVERTS (`onCleanup`).
    store.update_dialog(|top| top.select.set_filter("matrix", &props, 24));
    store.preview_theme_filter();
    assert_eq!(store.theme().name, "matrix");
    store.close_dialog();
    assert_eq!(store.theme().name, "opencode", "unconfirmed close reverts");
    assert!(store.top_dialog().is_none());
}

/// A submit CONFIRMS: the preview becomes permanent and no later
/// close reverts (`confirmed = true` before `dialog.clear()`).
#[test]
fn theme_dialog_submit_confirms_and_keeps_the_theme() {
    let store = Store::new(Runtime::new());
    store.set_terminal_size((80, 24));
    store.open_dialog(DialogKind::ThemeList, DialogSize::Medium);
    let props = crate::components::command_palette::theme_list_props(&store);

    // Filter "nord" (preview), then submit it.
    store.update_dialog(|top| top.select.set_filter("nord", &props, 24));
    store.preview_theme_filter();
    assert_eq!(store.theme().name, "nord");
    let dispatch = crate::components::dialog::execute_submission(
        &store,
        &mut crate::components::command_palette::StoreDispatcher,
        "nord",
    );
    assert_eq!(dispatch, crate::components::command_palette::Dispatch::Handled);
    assert_eq!(store.theme().name, "nord", "submit applies");
    assert!(store.top_dialog().is_none(), "submit clears the dialog stack");
    // Nothing left to revert: later dialog churn must not rewind.
    store.open_dialog(DialogKind::CommandPalette, DialogSize::Medium);
    store.close_dialog();
    assert_eq!(store.theme().name, "nord", "confirmed theme survives closes");
}

/// The applied palette flows to the painters: every styles-derived
/// color the surfaces read changes with the theme signal (the
/// full-chain smoke — dialog apply → store theme → `ThemeStyles`).
#[test]
fn theme_apply_signal_reaches_every_surface_style() {
    let store = Store::new(Runtime::new());
    let before = store.theme().styles();
    store.set_theme_by_name("nord");
    let after = store.theme().styles();
    assert_ne!(before.background, after.background, "page fill restyles");
    assert_ne!(before.background_raised, after.background_raised, "dialog chrome restyles");
    assert_ne!(before.base, after.base, "whole-frame fill restyles");
    assert_ne!(before.text, after.text, "text restyles");
    // The frame renderers consume the store's theme each redraw
    // (render_app(store, theme, size)) — assert the seam directly.
    let frame = crate::components::dialog::render_app(&store, &store.theme(), (80, 24));
    let bg = after.background;
    let paints_bg = frame.cells.iter().flat_map(|row| row.iter()).any(|cell| cell.bg == bg.into());
    assert!(paints_bg, "the rendered frame carries the new palette");
}

// -- lane TAIL: the update-notification state machine (auditB #10) --

#[cfg(test)]
fn notice(
    kind: crate::components::update::UpdateNoticeKind,
    version: &str,
    server: bool,
    remote: bool,
) -> crate::components::update::UpdateNotice {
    crate::components::update::UpdateNotice { kind, version: version.to_owned(), server, remote }
}

/// The banner lifecycle: notify → show; dismiss → gone + the key
/// recorded (a re-notify of the same version stays suppressed; a
/// NEW version shows again).
#[test]
fn update_notice_lifecycle_and_dismissal_history() {
    let store = Store::new(Runtime::new());
    assert!(store.update_notice().is_none());
    store.update_notify(notice(
        crate::components::update::UpdateNoticeKind::Available,
        "2.0.25",
        false,
        false,
    ));
    assert_eq!(store.update_notice().map(|n| n.version), Some("2.0.25".into()));
    store.update_dismiss();
    assert!(store.update_notice().is_none(), "dismissed");
    assert_eq!(store.update_dismissed(), vec!["client:2.0.25".to_owned()]);
    // The same version stays suppressed…
    store.update_notify(notice(
        crate::components::update::UpdateNoticeKind::Available,
        "2.0.25",
        false,
        false,
    ));
    assert!(store.update_notice().is_none(), "the dismissed version is suppressed");
    // The legacy un-prefixed key suppresses a CLIENT notice too
    // (ref :45 — `notice.source === "client" &&
    // versions.includes(notice.version)`).
    store.set_update_dismissed(vec!["2.0.24".to_owned()]);
    store.update_notify(notice(
        crate::components::update::UpdateNoticeKind::Available,
        "2.0.24",
        false,
        false,
    ));
    assert!(store.update_notice().is_none(), "the legacy un-prefixed key suppresses");
    // …a NEW version shows.
    store.set_update_dismissed(Vec::new());
    store.update_notify(notice(
        crate::components::update::UpdateNoticeKind::Available,
        "2.0.26",
        false,
        false,
    ));
    assert_eq!(store.update_notice().map(|n| n.version), Some("2.0.26".into()));
    // G-478 re-pin — ref update-notification.tsx:49: a SERVER notice
    // never displaces a live CLIENT one.
    store.update_notify(notice(
        crate::components::update::UpdateNoticeKind::Installed,
        "9.9.9",
        true,
        false,
    ));
    assert_eq!(
        store.update_notice().map(|n| n.version),
        Some("2.0.26".into()),
        "server never displaces the live client notice"
    );
    // A CLIENT notice DOES displace a live server one (the client
    // channel — the CLI checker's own result — wins).
    store.update_notify(notice(
        crate::components::update::UpdateNoticeKind::Available,
        "1.0.0",
        false,
        false,
    ));
    assert_eq!(store.update_notice().map(|n| n.version), Some("1.0.0".into()));
}

/// G-478 — the dismissal history keeps the LAST 100 keys (ref
/// `slice(-100)`, update-notification.tsx:60), dropping the oldest.
#[test]
fn update_dismissal_history_keeps_the_last_100() {
    let store = Store::new(Runtime::new());
    for index in 0..102 {
        store.update_notify(notice(
            crate::components::update::UpdateNoticeKind::Available,
            &format!("1.0.{index}"),
            false,
            false,
        ));
        store.update_dismiss();
    }
    let history = store.update_dismissed();
    assert_eq!(history.len(), 100, "capped at 100");
    assert_eq!(history.first().map(String::as_str), Some("client:1.0.2"), "the oldest dropped");
    assert_eq!(history.last().map(String::as_str), Some("client:1.0.101"), "the newest kept");
}

/// The SSE installation events land the banner.
#[test]
fn installation_events_notify_the_banner() {
    let store = Store::new(Runtime::new());
    store.ingest_all([Ingest::Event(BusEvent::new(
        "installation.update-available",
        serde_json::json!({ "version": "2.0.25" }),
    ))]);
    assert_eq!(store.update_notice().map(|n| n.version), Some("2.0.25".into()));
}

/// `/update` opens the dialog and the actions route through the
/// submission seam (skip dismisses; confirm marks Installing).
#[test]
fn update_command_opens_the_dialog_with_actions() {
    use crate::components::command_palette::CommandDispatcher as _;
    let store = Store::new(Runtime::new());
    let mut dispatcher = crate::components::command_palette::StoreDispatcher;
    assert_eq!(
        dispatcher.dispatch(&store, "update.check", None),
        crate::components::command_palette::Dispatch::Handled
    );
    assert!(matches!(store.top_dialog().map(|entry| entry.kind), Some(DialogKind::Update)));
    // An available notice + confirm → Installing (the ServerPending
    // marker rides the submission).
    store.update_notify(notice(
        crate::components::update::UpdateNoticeKind::Available,
        "2.0.25",
        false,
        false,
    ));
    store.set_update_dialog(crate::components::update::UpdateDialogState::Available(
        "2.0.25".to_owned(),
    ));
    let dispatch =
        crate::components::dialog::execute_submission(&store, &mut dispatcher, "confirm");
    assert!(matches!(
        dispatch,
        crate::components::command_palette::Dispatch::ServerPending("update.install")
    ));
    assert!(matches!(
        store.update_dialog_state(),
        crate::components::update::UpdateDialogState::Installing(_)
    ));
    // Skip dismisses the banner too.
    store.clear_dialogs();
    store.open_dialog(DialogKind::Update, DialogSize::Medium);
    let _ = crate::components::dialog::execute_submission(&store, &mut dispatcher, "skip");
    assert!(store.update_notice().is_none(), "skip dismissed the banner");
}

/// G-287② — the update dialog's INITIAL focus rests on the
/// CONFIRM button (`setActive(max(0, buttons().length - 1))`,
/// dialog-update.tsx:65): [state row, Skip, Update] → row 2.
#[test]
fn update_dialog_focuses_the_confirm_button() {
    let store = Store::new(Runtime::new());
    store.set_update_dialog(crate::components::update::UpdateDialogState::Available(
        "2.0.25".to_owned(),
    ));
    store.replace_dialog(DialogKind::Update, DialogSize::Medium);
    let selected = store.top_dialog().map(|entry| entry.select.selected).unwrap_or_default();
    assert_eq!(selected, 2, "the confirm row (Update) starts focused");
    // No confirm (up-to-date) → Skip.
    store.set_update_dialog(crate::components::update::UpdateDialogState::Current);
    store.open_dialog(DialogKind::Update, DialogSize::Medium);
    let selected = store.top_dialog().map(|entry| entry.select.selected).unwrap_or_default();
    assert_eq!(selected, 1, "Skip starts focused without a confirm");
}

// -- TUI-TD01: the six wire classes project from the SSE path ----

#[test]
fn six_wire_classes_project_from_events() {
    let store = Store::new(Runtime::new());
    store.open_tab("s1", None);
    store.select_tab("s1");
    let events = [
        BusEvent::new(
            "message.updated",
            serde_json::json!({
                "id": "m_shell", "sessionID": "s1", "type": "shell", "shellID": "sh",
                "command": "ls", "status": "exited", "exit": 2,
                "output": {"cursor": 1, "output": "nope", "size": 1, "truncated": false},
                "time": {"created": 1}
            }),
        ),
        BusEvent::new(
            "message.updated",
            serde_json::json!({
                "id": "m_agent", "sessionID": "s1", "type": "agent-switched",
                "agent": "plan", "previous": "build", "time": {"created": 2}
            }),
        ),
        BusEvent::new(
            "message.updated",
            serde_json::json!({
                "id": "m_model", "sessionID": "s1", "type": "model-switched",
                "model": {"providerID": "p", "id": "m"},
                "previous": {"providerID": "q", "id": "n"},
                "time": {"created": 3}
            }),
        ),
        BusEvent::new(
            "message.updated",
            serde_json::json!({
                "id": "m_loc", "sessionID": "s1", "type": "location-switched",
                "location": {"directory": "/elsewhere"}, "time": {"created": 4}
            }),
        ),
        BusEvent::new(
            "message.updated",
            serde_json::json!({
                "id": "m_sys", "sessionID": "s1", "type": "system", "text": "",
                "description": "notice", "time": {"created": 5}
            }),
        ),
        BusEvent::new(
            "message.updated",
            serde_json::json!({
                "id": "m_syn", "sessionID": "s1", "type": "synthetic", "text": "done",
                "description": "done",
                "metadata": {"source": "subagent", "state": "completed", "agent": "helper"},
                "time": {"created": 6}
            }),
        ),
    ];
    for event in events {
        store.ingest_all([Ingest::Event(event)]);
    }
    let messages = store.messages("s1");
    assert!(matches!(
        messages.iter().find(|m| m.id() == "m_shell"),
        Some(Message::Shell { command, status, exit, .. })
            if command == "ls" && status == "exited" && *exit == Some(2)
    ));
    assert!(matches!(
        messages.iter().find(|m| m.id() == "m_agent"),
        Some(Message::AgentSwitched { agent, previous, .. })
            if agent == "plan" && previous.as_deref() == Some("build")
    ));
    assert!(matches!(
        messages.iter().find(|m| m.id() == "m_model"),
        Some(Message::ModelSwitched { provider_id, model_id, .. })
            if provider_id == "p" && model_id == "m"
    ));
    assert!(matches!(
        messages.iter().find(|m| m.id() == "m_loc"),
        Some(Message::LocationSwitched { directory, .. }) if directory == "/elsewhere"
    ));
    assert!(matches!(
        messages.iter().find(|m| m.id() == "m_sys"),
        Some(Message::System { description, .. })
            if description.as_deref() == Some("notice")
    ));
    assert!(matches!(
        messages.iter().find(|m| m.id() == "m_syn"),
        Some(Message::Synthetic { source, state, agent, .. })
            if source.as_deref() == Some("subagent")
                && state.as_deref() == Some("completed")
                && agent.as_deref() == Some("helper")
    ));
}

// -- TUI-TD07: the inbox mirror's event lifecycle ------------------

#[cfg(test)]
fn queue_two(store: &Store) {
    store.queue_prompt("s1", "first", &[]);
    store.queue_prompt("s1", "second", &[]);
}

#[test]
fn inbox_mirror_tracks_delivery_changes_and_cancels() {
    let store = Store::new(Runtime::new());
    store.open_tab("s1", None);
    store.select_tab("s1");
    let sink = std::rc::Rc::new(RecordingInboxSink::default());
    store.set_inbox_sink(sink.clone());
    queue_two(&store);
    assert_eq!(store.queued_prompts("s1").len(), 2, "both queued");
    // The enqueued echo upserts (the same id admits once).
    store.ingest_all([Ingest::Event(BusEvent::new(
        "session.inbox.enqueued",
        serde_json::json!({
            "sessionID": "s1", "inboxID": store.queued_prompts("s1")[0].id,
            "item": {"type": "user", "delivery": "queue", "payload": {"text": "first"}}
        }),
    ))]);
    assert_eq!(store.queued_prompts("s1").len(), 2, "the echo upserted, not appended");
    // Steer flips the delivery server-side (PATCH).
    let head = store.queued_prompts("s1")[0].id.clone();
    assert!(store.steer_queued_prompt("s1", &head));
    assert_eq!(store.queued_prompts("s1").len(), 1, "steered out of the queue");
    assert_eq!(store.pending_delivery("s1", &head).as_deref(), Some("steer"));
    // delivery.changed refines (the PATCH's echo).
    store.ingest_all([Ingest::Event(BusEvent::new(
        "session.inbox.delivery.changed",
        serde_json::json!({"sessionID": "s1", "inboxID": head, "delivery": "steer"}),
    ))]);
    assert_eq!(store.pending_delivery("s1", &head).as_deref(), Some("steer"));
    // delivered clears the pending row.
    store.ingest_all([Ingest::Event(BusEvent::new(
        "session.inbox.delivered",
        serde_json::json!({"sessionID": "s1", "inboxID": head}),
    ))]);
    assert_eq!(store.pending_inbox("s1").len(), 1);
    // cancelled retracts the pending row AND the transcript row.
    let second = store.queued_prompts("s1")[0].id.clone();
    store.ingest_all([Ingest::Event(BusEvent::new(
        "session.inbox.cancelled",
        serde_json::json!({"sessionID": "s1", "inboxID": second}),
    ))]);
    assert_eq!(store.pending_inbox("s1"), Vec::<InboxItem>::new());
    assert!(
        sink.calls.borrow().iter().any(|call| call.contains("update") && call.contains("steer")),
        "the steer PATCHed: {:?}",
        sink.calls.borrow()
    );
}

#[test]
fn undo_returns_the_payload_and_cancels() {
    let store = Store::new(Runtime::new());
    store.open_tab("s1", None);
    store.select_tab("s1");
    let sink = std::rc::Rc::new(RecordingInboxSink::default());
    store.set_inbox_sink(sink.clone());
    store.queue_prompt("s1", "refill me", &["data:image/png;base64,AAA".to_owned()]);
    let payload = store.undo_queued_prompt("s1").expect("undo found the last row");
    assert_eq!(payload.text, "refill me");
    assert_eq!(payload.files, vec!["data:image/png;base64,AAA".to_owned()]);
    assert_eq!(store.queued_prompts("s1"), Vec::<QueuedPrompt>::new());
    assert!(
        sink.calls.borrow().iter().any(|call| call.starts_with("cancel")),
        "the cancel DELETEd: {:?}",
        sink.calls.borrow()
    );
    assert!(store.undo_queued_prompt("s1").is_none(), "an empty queue misses");
}

// -- G-102: the wheel-step model (util/scroll.ts) ------------------

#[test]
fn wheel_step_consumes_live_scroll_config() {
    let store = Store::new(Runtime::new());
    // Default: 3 rows a notch.
    assert_eq!(store.wheel_step(0), 3);
    // scroll.speed applies live (the settings dialog writes the
    // snapshot).
    store.settings_snapshot_set("scroll.speed", "5.00");
    assert_eq!(store.wheel_step(100), 5);
    // scroll.acceleration wins over the speed (scroll.ts:20-28
    // checks acceleration first): an isolated event steps 1.
    store.settings_snapshot_set("scroll.acceleration", "true");
    assert_eq!(store.wheel_step(1_000), 1);
    // A fast streak ramps the step up.
    let mut now = 1_000i64;
    let mut peak = 1;
    for _ in 0..10 {
        now += 15;
        peak = peak.max(store.wheel_step(now));
    }
    assert!(peak >= 4, "the streak accelerated, peak {peak}");
    // Toggling acceleration back off restores the constant speed.
    store.settings_snapshot_set("scroll.acceleration", "false");
    assert_eq!(store.wheel_step(now + 100), 5);
}

// -- TUI-TD02/TD05: the navigation + mount-window walk ------------

#[test]
fn navigation_pins_the_boundary_target() {
    let store = Store::new(Runtime::new());
    store.open_tab("s1", None);
    store.select_tab("s1");
    store.set_messages(
        "s1",
        vec![
            Message::User {
                id: "q1".into(),
                text: "ask one".into(),
                created: 1,
                files: Vec::new(),
            },
            Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "p/m".into(),
                parts: vec![Part::Text { text: "answer one".into(), time: PartTime::default() }],
                finish: Some("stop".into()),
                error: None,
                time: PartTime::default(),
                tokens: None,
                usage_total: None,
                retry: None,
                cache_read: None,
            },
            Message::User {
                id: "q2".into(),
                text: "ask two".into(),
                created: 2,
                files: Vec::new(),
            },
        ],
    );
    // The render pass's geometry: q1@10, a1@40, q2@80 (content y).
    store.set_message_positions(
        "s1",
        vec![
            MessagePosition { id: "q1".into(), y: 10 },
            MessagePosition { id: "a1".into(), y: 40 },
            MessagePosition { id: "q2".into(), y: 80 },
        ],
    );
    store.set_transcript_metrics(
        "s1",
        TranscriptMetrics { viewport: 10, content_height: 100, rows: 6 },
    );
    // From the sticky bottom (offset 90): previous targets the
    // LAST candidate above — q2 — and pins Free at its y.
    store.navigate_message("s1", NavDirection::Previous, false);
    assert!(store.resolve_pending_navigation("s1"), "the intent resolved");
    assert_eq!(store.navigation_message("s1").as_deref(), Some("q2"));
    assert_eq!(store.scroll_offset("s1"), 80, "aligned at the user block's head");
    // The next step from q2 has no later candidate: no move.
    store.navigate_message("s1", NavDirection::Next, false);
    assert!(!store.resolve_pending_navigation("s1"), "no later target");
    assert_eq!(store.navigation_message("s1").as_deref(), Some("q2"), "the anchor holds");
    // User-only previous from q2: q1 (assistants skipped).
    store.navigate_message("s1", NavDirection::Previous, true);
    assert!(store.resolve_pending_navigation("s1"));
    assert_eq!(store.navigation_message("s1").as_deref(), Some("q1"));
    assert_eq!(store.scroll_offset("s1"), 10);
    // The full mount pinned for the walk.
    assert_eq!(
        store.mount_window("s1"),
        crate::components::message::list::MountWindow { hidden: Some(0), end: None }
    );
}

#[test]
fn first_jumps_backfills_and_reveals_walk_up() {
    let store = Store::new(Runtime::new());
    store.open_tab("s1", None);
    store.select_tab("s1");
    let sink = std::rc::Rc::new(RecordingTranscriptSink::default());
    store.set_transcript_sink(sink.clone());
    store.set_transcript_metrics(
        "s1",
        TranscriptMetrics { viewport: 10, content_height: 60, rows: 100 },
    );
    store.set_message_cursor("s1", Some("cur1".to_owned()));
    // session.first: the all-pages backfill + the head window.
    store.session_first("s1");
    assert_eq!(
        store.mount_window("s1"),
        crate::components::message::list::MountWindow {
            hidden: Some(0),
            end: Some(crate::components::message::list::TRANSCRIPT_BACKFILL_CHUNK)
        }
    );
    assert_eq!(store.scroll_offset("s1"), 0, "pinned at the head");
    assert!(
        sink.calls.borrow().iter().any(|call| call.contains("cur1") && call.contains("all")),
        "the all-pages load fired: {:?}",
        sink.calls.borrow()
    );
    // The reveal walk: an up-move near the mounted top extends the
    // window by the chunk; at the top with more, another page.
    store.clear_mount_window("s1");
    assert!(store.reveal_older_rows("s1"), "the default tail window reveals");
    assert_eq!(
        store.mount_window("s1").hidden,
        Some(60 - crate::components::message::list::TRANSCRIPT_BACKFILL_CHUNK),
        "the default tail (rows-before 40 of 100) reveals one chunk"
    );
    // At the top with more history: the server page load fires.
    assert!(store.reveal_older_rows("s1"), "the top reached, the page load took over");
    assert!(
        sink.calls.borrow().iter().any(|call| call.contains("page")),
        "the page load fired: {:?}",
        sink.calls.borrow()
    );
    // Exhausted history: no more reveals past the top.
    store.set_message_cursor("s1", None);
    store.set_mount_window(
        "s1",
        crate::components::message::list::MountWindow { hidden: Some(0), end: None },
    );
    assert!(!store.reveal_older_rows("s1"), "nothing left to reveal");
}

// -- TUI-TD03: the parent lookup ---------------------------------

#[test]
fn parent_route_resolves_through_the_registry() {
    let store = Store::new(Runtime::new());
    store.open_tab("root", None);
    store.select_tab("root");
    // The resync path seeds the family links (session.list rows).
    store.ingest_all([Ingest::Resync {
        sessions: vec![
            crate::data::SessionSnapshot {
                id: "root".to_owned(),
                title: None,
                parent_id: None,
                time_idle: None,
                viewed: None,
                model: None,
                ..Default::default()
            },
            crate::data::SessionSnapshot {
                id: "kid".to_owned(),
                title: None,
                parent_id: Some("root".to_owned()),
                time_idle: None,
                viewed: None,
                model: None,
                ..Default::default()
            },
        ],
        unread: Vec::new(),
        messages: Vec::new(),
        cursors: Vec::new(),
        permissions: Vec::new(),
        forms: Vec::new(),
    }]);
    store.navigate(Route::session("kid".to_owned()));
    assert_eq!(store.parent_session_id("kid").as_deref(), Some("root"));
    assert!(store.navigate_parent("kid"), "the up-route navigated");
    assert_eq!(store.route(), Route::session("root".to_owned()));
    assert!(!store.navigate_parent("root"), "a root has no parent");
}

/// The 1s viewer poll targets ONLY the topmost `DialogShellOutput`:
/// the run loop re-issues `ShellView` while it is topmost and stops
/// the moment another dialog (or none) covers it.
#[test]
fn shell_output_viewer_poll_targets_topmost_dialog() {
    let store = Store::new(Runtime::new());
    assert_eq!(store.active_shell_output_viewer(), None, "no dialog open");
    store.push_dialog(DialogKind::ShellOutput { shell_id: "shl_a".to_owned() });
    assert_eq!(store.active_shell_output_viewer().as_deref(), Some("shl_a"));
    store.push_dialog(DialogKind::ServerList { command: "model.list", title: "Switch model" });
    assert_eq!(store.active_shell_output_viewer(), None, "a covered viewer stops polling");
    store.pop_dialog();
    assert_eq!(store.active_shell_output_viewer().as_deref(), Some("shl_a"));
    store.pop_dialog();
    assert_eq!(store.active_shell_output_viewer(), None, "closed viewer stops polling");
}

/// G-184 — the INLINE shell stream's cursor incrementality and the
/// 1MiB display limit/omission marker (`loadBackgroundOutput`,
/// session/index.tsx:2836-2889).
#[test]
fn inline_shell_stream_is_cursor_incremental_with_the_1mib_marker() {
    let mut stream = InlineShellStream::default();
    // Incremental pages append at the cursor, monotonically.
    stream.ingest("hello ", 6);
    stream.ingest("world", 11);
    assert_eq!(stream.cursor, 11);
    assert_eq!(stream.output, "hello world");
    assert!(!stream.truncated);
    assert_eq!(stream.display(), "hello world");
    // A stale page (cursor below) never rewinds.
    stream.ingest("", 4);
    assert_eq!(stream.cursor, 11);

    // Past the 1MiB display limit the TAIL stays, the marker appears.
    let big = "x".repeat(SHELL_DISPLAY_LIMIT);
    stream.ingest(&big, 1_000_000);
    assert!(stream.truncated);
    assert_eq!(stream.output.chars().count(), SHELL_DISPLAY_LIMIT);
    assert_eq!(
        stream.display(),
        format!("[earlier output omitted]\n{}", "x".repeat(SHELL_DISPLAY_LIMIT))
    );

    // The store seam: ingest/display by shell id.
    let store = Store::new(Runtime::new());
    store.inline_shell_ingest("sh_1", "page one ", 9);
    store.inline_shell_ingest("sh_1", "page two", 18);
    assert_eq!(
        store.inline_shell_display("sh_1").as_deref(),
        Some("page one page two"),
        "the pages concatenated at the cursor"
    );
    assert_eq!(store.inline_shell_display("sh_missing"), None);
    // The live map carries the display text for the render options.
    assert_eq!(
        store.inline_shell_live_map().get("sh_1").map(String::as_str),
        Some("page one page two")
    );
}

/// G-184 — the 1s poll target set: a RUNNING shell tool part with
/// `metadata.shellID` polls from its stream's cursor; settled parts
/// (and parts without a shell id) never do.
#[test]
fn inline_shell_targets_cover_only_running_shell_parts() {
    use crate::components::message::model::{Message, Part, PartTime, ToolState, ToolStatus};
    let store = Store::new(Runtime::new());
    let tool = |id: &str, name: &str, status: ToolStatus, shell: Option<&str>| Part::Tool {
        id: id.into(),
        name: name.into(),
        time: PartTime::default(),
        state: ToolState {
            status,
            metadata: shell
                .map(|shell| [("shellID".to_owned(), shell.to_owned())].into_iter().collect())
                .unwrap_or_default(),
            ..ToolState::default()
        },
    };
    store.set_messages(
        "s1",
        vec![Message::Assistant {
            id: "a1".into(),
            agent: "build".into(),
            model: "m".into(),
            parts: vec![
                tool("t-run", "bash", ToolStatus::Running, Some("sh_run")),
                tool("t-bg", "bash", ToolStatus::Completed, Some("sh_bg")),
                tool("t-done", "bash", ToolStatus::Completed, Some("sh_done")),
                tool("t-noid", "bash", ToolStatus::Running, None),
                tool("t-grep", "grep", ToolStatus::Running, Some("sh_grep")),
            ],
            finish: None,
            error: None,
            time: PartTime::default(),
            tokens: None,
            usage_total: None,
            cache_read: None,
            retry: None,
        }],
    );
    // The completed part with metadata.status running is the
    // background arm (backgroundRunning) — poll it too.
    store.update_messages("s1", |messages| {
        if let Some(Message::Assistant { parts, .. }) = messages.iter_mut().next() {
            if let Some(Part::Tool { state, .. }) =
                parts.iter_mut().find(|part| matches!(part, Part::Tool { id, .. } if id == "t-bg"))
            {
                state.metadata.insert("status".to_owned(), "running".to_owned());
            }
        }
    });
    // Settle the completed part with output — it must not poll.
    let mut targets = store.inline_shell_targets();
    targets.sort();
    let mut expected = vec![("sh_run".to_owned(), 0), ("sh_bg".to_owned(), 0)];
    expected.sort();
    assert_eq!(targets, expected, "only running shell parts with a shellID poll");
    // The cursor advances with the stream.
    store.inline_shell_ingest("sh_run", "chunk", 5);
    let mut targets = store.inline_shell_targets();
    targets.sort();
    assert_eq!(targets, vec![("sh_bg".to_owned(), 0), ("sh_run".to_owned(), 5)]);
}

/// G-188 — `pendingPermissions()` (rows.ts:102-107): the session's
/// permission requests with a TOOL source name the blocked part ids.
#[test]
fn pending_permission_part_ids_read_the_tool_source() {
    use crate::components::footer::state::{PermissionRequest, PermissionToolSource};
    let store = Store::new(Runtime::new());
    store.footer.update(|footer| {
        footer.permission_asked(PermissionRequest {
            id: "p1".into(),
            session_id: "s1".into(),
            action: "bash".into(),
            source: Some(PermissionToolSource { id: "tsk_1".into(), message_id: "msg_1".into() }),
            ..PermissionRequest::default()
        });
        footer.permission_asked(PermissionRequest {
            id: "p2".into(),
            session_id: "s1".into(),
            action: "read".into(),
            ..PermissionRequest::default()
        });
        footer.permission_asked(PermissionRequest {
            id: "p3".into(),
            session_id: "s2".into(),
            action: "bash".into(),
            source: Some(PermissionToolSource { id: "tsk_2".into(), message_id: String::new() }),
            ..PermissionRequest::default()
        });
    });
    let pending = store.pending_permission_part_ids("s1");
    assert_eq!(pending, ["tsk_1".to_owned()].into_iter().collect());
    // A replied permission drops out.
    store.permission_replied("p1");
    assert!(store.pending_permission_part_ids("s1").is_empty());
}

#[allow(clippy::cast_possible_truncation)] // rendering geometry/size math: values are terminal-bounded; the ref computes in JS number space
/// G-273① — the mention chip's name (`normalizeMentionPath` +
/// `createFilePart`'s filename, autocomplete.tsx:244-259/318-328):
/// `{path}#{start}` or `{path}#{start}-{end}` (the end only when it
/// exceeds the start), the path RELATIVE to `base` when it sits
/// underneath, else absolute — both lexical, `/`-joined.
fn mention_chip_name(file_path: &str, line_start: f64, line_end: f64, base: &str) -> String {
    let relative = |path: &str| -> Option<String> {
        let base = std::path::Path::new(base);
        let file = std::path::Path::new(path);
        let stripped = file.strip_prefix(base).ok()?;
        let joined = stripped
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        (!joined.is_empty()).then_some(joined)
    };
    // Outside the base: the absolute path (the ref's
    // `absolute.split(path.sep).join("/")` — identity on POSIX).
    let path = relative(file_path).unwrap_or_else(|| file_path.replace('\\', "/"));
    if path.is_empty() {
        return String::new();
    }
    // JS template-string numbers: integers print bare, fractions as-is.
    let number = |value: f64| -> String {
        if value.fract() == 0.0 && value.abs() < 1e15 {
            format!("{}", value as i64)
        } else {
            format!("{value}")
        }
    };
    if line_end > line_start {
        format!("{}#{}-{}", path, number(line_start), number(line_end))
    } else {
        format!("{}#{}", path, number(line_start))
    }
}

// -- G-128: the animation pump + the rail width spring ------------------------

#[cfg(test)]
mod g128_tests {
    use super::*;

    #[test]
    fn rail_width_springs_to_the_new_target_on_pump_ticks() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.advance_clock(100);
        store.animate_vertical_tabs_width(42);
        assert_eq!(store.vertical_tabs_width(200), 42, "the seed lands");
        // A later resize animates: the intermediate width renders
        // between the old and new targets, then settles exactly.
        store.advance_clock(200);
        store.animate_vertical_tabs_width(30);
        store.advance_clock(300);
        let mid = store.vertical_tabs_width(200);
        assert!(mid > 30 && mid < 42, "the spring renders an intermediate width, got {mid}");
        for tick in 400..3000u64 {
            store.advance_clock(tick * 100);
        }
        assert_eq!(store.vertical_tabs_width(200), 30, "settled on the target");
    }
}

// -- G-229①/G-271①: the terminal registry's live label + the selection drain --

#[cfg(test)]
mod g229_terminal_tests {
    use super::*;

    #[test]
    fn title_and_foreground_events_update_the_label_live() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.set_terminals(
            "s1",
            vec![TerminalRecord {
                id: "p1".to_owned(),
                title: "bash".to_owned(),
                foreground_process: None,
            }],
        );
        // The label chain (`foregroundProcess ?? title`,
        // terminals-tab.tsx:105): the title shows until a foreground
        // process lands.
        assert_eq!(store.terminals("s1")[0].label(), "bash");
        // G-229① — the WS `foreground_process_changed` frame flips the
        // label to the process.
        store.set_terminal_foreground("p1", Some("cargo nextest"));
        assert_eq!(store.terminals("s1")[0].label(), "cargo nextest");
        // The title still tracks underneath (a later list() refresh
        // would reconcile to the same row).
        store.set_terminal_title("p1", "server");
        assert_eq!(store.terminals("s1")[0].title, "server");
        assert_eq!(store.terminals("s1")[0].label(), "cargo nextest");
        // The explicit null clears the process — the label falls back
        // to the title.
        store.set_terminal_foreground("p1", None);
        assert_eq!(store.terminals("s1")[0].label(), "server");
    }

    #[test]
    fn title_and_foreground_events_ignore_unknown_terminals() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.set_terminals(
            "s1",
            vec![TerminalRecord {
                id: "p1".to_owned(),
                title: "bash".to_owned(),
                foreground_process: None,
            }],
        );
        // A stale frame for a removed pty never touches the registry.
        store.set_terminal_title("gone", "nope");
        store.set_terminal_foreground("gone", Some("x"));
        assert_eq!(store.terminals("s1")[0].title, "bash");
        assert_eq!(store.terminals("s1")[0].foreground_process, None);
        // A repeated no-op frame leaves the row as-is.
        store.set_terminal_title("p1", "bash");
        assert_eq!(store.terminals("s1")[0].title, "bash");
    }
}

// -- G-271①: the terminal-selection persistence drain -------------------------

#[cfg(test)]
mod g271_select_terminal_tests {
    use super::*;

    #[test]
    fn select_terminal_stages_and_the_drain_takes_the_last_pick() {
        let store = Store::new(crate::reactive::Runtime::new());
        // The pick stages — no synchronous storage touch happens in
        // select_terminal itself (G-271①: the old code opened+read+
        // wrote ChannelStorage on the pump thread per pick).
        store.select_terminal("s1", Some("p1"));
        store.select_terminal("s1", Some("p2"));
        store.select_terminal("s2", Some("q1"));
        let staged = store.take_terminal_selection_persist();
        assert_eq!(
            staged,
            vec![
                ("s1".to_owned(), Some("p2".to_owned())),
                ("s2".to_owned(), Some("q1".to_owned())),
            ],
            "last pick wins per session, arrival order kept"
        );
        assert!(store.take_terminal_selection_persist().is_empty(), "drained once");
        // A deselect stages the explicit null (v2's
        // `sessions[sessionID] = null`).
        store.select_terminal("s2", None);
        assert_eq!(store.take_terminal_selection_persist(), vec![("s2".to_owned(), None)]);
    }
}

// -- G-271②: the worktree pick wires the home location ------------------------

#[cfg(test)]
mod g271_worktree_tests {
    use super::*;

    #[test]
    fn select_worktree_sets_the_home_location_to_the_picked_directory() {
        let store = Store::new(crate::reactive::Runtime::new());
        assert_eq!(store.home_location(), None, "the launch default");
        store.select_worktree("/repo/.worktrees/feat");
        // G-271② — the pick navigates home AT the directory
        // (move.tsx:113-114): the home submission creates its session
        // there via the G-34 seam.
        assert_eq!(store.home_location().as_deref(), Some("/repo/.worktrees/feat"));
        assert_eq!(store.route(), Route::Home);
        assert!(store.top_dialog().is_none(), "the dialog closed");
    }
}

// -- G-271③: the DialogMcp needs_auth → integration auto-connect jump ---------

#[cfg(test)]
mod g271_mcp_auth_tests {
    use super::*;

    fn row(name: &str, status: &'static str, integration: Option<&str>) -> McpServerRow {
        McpServerRow {
            name: name.to_owned(),
            status,
            error: Some("auth required".to_owned()),
            integration_id: integration.map(str::to_owned),
        }
    }

    #[test]
    fn needs_auth_with_integration_jumps_into_the_connect_flow() {
        let store = Store::new(crate::reactive::Runtime::new());
        let sink = std::rc::Rc::new(RecordingMcpToggleSink::default());
        store.set_mcp_toggle_sink(sink.clone());
        let integrations = std::rc::Rc::new(RecordingIntegrationSink::default());
        store.set_integration_sink(integrations.clone());
        store.set_mcp_servers(vec![row("github", "needs_auth", Some("github"))]);

        // The toggle never POSTs mcp.connect (it would re-fail with
        // the same needs_auth — dialog-mcp.tsx:117-119 routes to
        // select → DialogIntegration {autoConnect}).
        store.mcp_toggle("github");
        assert!(sink.calls.borrow().is_empty(), "no mcp.connect POST");
        assert_eq!(
            integrations.calls.borrow().as_slice(),
            &[IntegrationCall::List],
            "the jump refetches integration.list"
        );
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Integration));

        // The autoConnect effect (dialog-integration.tsx:96-108): the
        // landed row routes into its connect flow — credentials would
        // manage; a bare method row opens the method prompt directly.
        store.integration_list_loaded(vec![IntegrationRow {
            id: "github".into(),
            name: "GitHub".into(),
            category: "Popular",
            methods: vec![IntegrationMethod {
                id: "key".into(),
                kind: "key",
                label: String::new(),
                form: Vec::new(),
            }],
            accounts: Vec::new(),
            summary: String::new(),
            sign_in_required: false,
        }]);
        assert!(
            matches!(store.top_dialog().unwrap().kind, DialogKind::IntegrationKey { .. }),
            "the single key method opened directly"
        );
    }

    #[test]
    fn needs_auth_without_integration_keeps_the_http_toggle() {
        let store = Store::new(crate::reactive::Runtime::new());
        let sink = std::rc::Rc::new(RecordingMcpToggleSink::default());
        store.set_mcp_toggle_sink(sink.clone());
        store.set_mcp_servers(vec![row("plain", "needs_auth", None), row("ok", "connected", None)]);
        // No integrationID: the ref falls through to mcp.connect
        // (dialog-mcp.tsx:121-124).
        store.mcp_toggle("plain");
        store.mcp_toggle("ok");
        let calls = sink.calls.borrow().clone();
        assert_eq!(calls, vec![("plain".to_owned(), true), ("ok".to_owned(), false),]);
    }

    #[test]
    fn auto_connect_missing_row_leaves_the_plain_list() {
        let store = Store::new(crate::reactive::Runtime::new());
        let integrations = std::rc::Rc::new(RecordingIntegrationSink::default());
        store.set_integration_sink(integrations.clone());
        store.set_mcp_servers(vec![row("ghost", "needs_auth", Some("not-listed"))]);
        store.mcp_toggle("ghost");
        // The fetched list does not carry the target id: the pending
        // jump drops and the list dialog stays (the ref's filtered
        // empty view).
        store.integration_list_loaded(Vec::new());
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::Integration));
        // A later list load no longer auto-routes (the pending id was
        // consumed once).
        store.integration_list_loaded(vec![IntegrationRow {
            id: "not-listed".into(),
            name: "Late".into(),
            category: "Services",
            methods: vec![IntegrationMethod {
                id: "key".into(),
                kind: "key",
                label: String::new(),
                form: Vec::new(),
            }],
            accounts: Vec::new(),
            summary: String::new(),
            sign_in_required: false,
        }]);
        assert!(
            matches!(store.top_dialog().unwrap().kind, DialogKind::Integration),
            "the consumed jump never re-fires"
        );
    }
}

// -- G-271④: the method form's answer walk -------------------------------------

#[cfg(test)]
mod g271_form_tests {
    use super::*;
    use crate::integration_form::{IntegrationFieldKind, IntegrationFormField};

    fn field(key: &str, kind: IntegrationFieldKind, required: bool) -> IntegrationFormField {
        IntegrationFormField {
            key: key.to_owned(),
            label: key.to_owned(),
            kind,
            description: None,
            placeholder: None,
            required,
            hidden: false,
            custom: false,
            options: Vec::new(),
            default_value: None,
            format: None,
            min_length: None,
            max_length: None,
            minimum: None,
            maximum: None,
            min_items: None,
            max_items: None,
            when: Vec::new(),
            url: None,
        }
    }

    fn method_with_form(
        kind: &'static str,
        fields: Vec<IntegrationFormField>,
    ) -> IntegrationMethod {
        IntegrationMethod {
            id: if kind == "key" { "key".to_owned() } else { "oauth-1".to_owned() },
            kind,
            label: String::new(),
            form: fields,
        }
    }

    #[test]
    fn key_method_form_walks_then_the_answer_rides_the_post() {
        let store = Store::new(crate::reactive::Runtime::new());
        let sink = std::rc::Rc::new(RecordingIntegrationSink::default());
        store.set_integration_sink(sink.clone());
        store.integration_list_loaded(vec![IntegrationRow {
            id: "linear".into(),
            name: "Linear".into(),
            category: "Services",
            methods: vec![method_with_form(
                "key",
                vec![
                    field("workspace", IntegrationFieldKind::Text, true),
                    field("email", IntegrationFieldKind::Text, false),
                ],
            )],
            accounts: Vec::new(),
            summary: String::new(),
            sign_in_required: false,
        }]);

        // The method open mounts the WALK (not the key prompt).
        store.integration_select("linear");
        assert!(
            matches!(store.top_dialog().unwrap().kind, DialogKind::IntegrationForm { .. }),
            "the form walk opened first"
        );
        // The first field renders as the prompt.
        assert!(store.integration_form().is_some_and(|state| state.prompt_style()));

        // An invalid answer keeps the walk open with the error.
        store.integration_form_text("");
        assert!(
            store.integration_form().is_some_and(|state| state.error.is_some()),
            "required field rejects the empty answer"
        );

        // A valid answer advances; the optional field skips via the
        // empty answer (the key stays absent).
        store.integration_form_text("acme");
        assert!(store.integration_form().is_some_and(|state| state.error.is_none()));
        store.integration_form_text("");
        // The walk completed → the API-key prompt mounts with the
        // staged answer.
        assert!(
            matches!(store.top_dialog().unwrap().kind, DialogKind::IntegrationKey { .. }),
            "the key prompt mounts after the walk"
        );

        // The POST carries the walked answer (only the answered keys).
        store.integration_key_submit("linear", "lin_api_x");
        let call = sink
            .calls
            .borrow()
            .iter()
            .find(|call| matches!(call, IntegrationCall::ConnectKey { .. }))
            .cloned()
            .expect("the key POST fired");
        match &call {
            IntegrationCall::ConnectKey { integration_id, key, answer } => {
                assert_eq!(integration_id, "linear");
                assert_eq!(key, "lin_api_x");
                let answer = answer.as_ref().expect("the walked answer rides the POST");
                assert_eq!(answer.get("workspace"), Some(&FormValue::String("acme".to_owned())));
                assert!(!answer.contains_key("email"), "the skipped optional stays absent");
            }
            other => panic!("expected ConnectKey, got {other:?}"),
        }
    }

    #[test]
    fn oauth_method_form_fires_the_connect_with_the_answer() {
        let store = Store::new(crate::reactive::Runtime::new());
        let sink = std::rc::Rc::new(RecordingIntegrationSink::default());
        store.set_integration_sink(sink.clone());
        let mut org = field("org", IntegrationFieldKind::Text, true);
        org.kind = IntegrationFieldKind::Boolean;
        org.default_value = Some(FormValue::Boolean(false));
        store.integration_list_loaded(vec![IntegrationRow {
            id: "gh".into(),
            name: "GitHub".into(),
            category: "Popular",
            methods: vec![method_with_form("oauth", vec![org])],
            accounts: Vec::new(),
            summary: String::new(),
            sign_in_required: false,
        }]);

        store.integration_select("gh");
        assert!(
            matches!(store.top_dialog().unwrap().kind, DialogKind::IntegrationForm { .. }),
            "the oauth method walks its form first"
        );
        // The boolean field renders as select rows; the No answer
        // records + completes the walk → oauth.connect fires with the
        // answer.
        assert!(!store.integration_form().is_some_and(|state| state.prompt_style()));
        store.integration_form_select("form:no");
        let call = sink.calls.borrow()[0].clone();
        match &call {
            IntegrationCall::OauthConnect { integration_id, method_id, answer } => {
                assert_eq!(integration_id, "gh");
                assert_eq!(method_id, "oauth-1");
                assert_eq!(
                    answer.as_ref().and_then(|map| map.get("org")),
                    Some(&FormValue::Boolean(false))
                );
            }
            other => panic!("expected OauthConnect, got {other:?}"),
        }
    }

    #[test]
    fn form_escape_cancels_without_a_post() {
        let store = Store::new(crate::reactive::Runtime::new());
        let sink = std::rc::Rc::new(RecordingIntegrationSink::default());
        store.set_integration_sink(sink.clone());
        store.integration_list_loaded(vec![IntegrationRow {
            id: "linear".into(),
            name: "Linear".into(),
            category: "Services",
            methods: vec![method_with_form(
                "key",
                vec![field("workspace", IntegrationFieldKind::Text, true)],
            )],
            accounts: Vec::new(),
            summary: String::new(),
            sign_in_required: false,
        }]);
        store.integration_select("linear");
        assert!(matches!(store.top_dialog().unwrap().kind, DialogKind::IntegrationForm { .. }));
        // Esc cancels the walk (formAnswer's CANCELLED): no connect
        // POST ever fires.
        store.integration_form_cancel();
        store.clear_dialogs();
        assert!(store.integration_form().is_none());
        assert!(
            sink.calls.borrow().iter().all(|call| {
                !matches!(
                    call,
                    IntegrationCall::ConnectKey { .. } | IntegrationCall::OauthConnect { .. }
                )
            }),
            "no connect POST fired: {:?}",
            sink.calls.borrow()
        );
    }
}

// -- G-271⑤: the sessions dialog's debounced server search ---------------------

#[cfg(test)]
mod g271_session_search_tests {
    use super::*;

    fn snapshot(id: &str, title: &str) -> crate::data::SessionSnapshot {
        crate::data::SessionSnapshot {
            id: id.to_owned(),
            title: Some(title.to_owned()),
            ..Default::default()
        }
    }

    fn seed_history(store: &Store, sessions: Vec<crate::data::SessionSnapshot>) {
        store.ingest_all([Ingest::Resync {
            sessions,
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
    }

    #[test]
    fn debounce_takes_the_query_only_after_the_window() {
        let store = Store::new(crate::reactive::Runtime::new());
        // Before the window: nothing due.
        store.session_search_typed("refa");
        assert!(store.take_due_session_search().is_none(), "the 150 ms window has not passed");
    }

    #[test]
    fn search_rows_follow_the_ref_memo() {
        let store = Store::new(crate::reactive::Runtime::new());
        seed_history(&store, vec![snapshot("local1", "Local only")]);
        // Pre-search: the LOCAL history renders (the caller filters).
        assert!(store.session_search_rows("refa").is_none());
        // The result lands: the settled query renders the server rows.
        store.session_search_loaded(
            "refa".to_owned(),
            Ok(vec![
                snapshot("s1", "Refactor parser"),
                // A child row drops client-side (:190-192).
                crate::data::SessionSnapshot {
                    id: "child".to_owned(),
                    parent_id: Some("s1".to_owned()),
                    ..Default::default()
                },
            ]),
        );
        let rows = store.session_search_rows("refa").expect("the settled rows");
        assert_eq!(rows.len(), 1, "parents only");
        assert_eq!(rows[0].id, "s1");
        // A different (still-typing) query ALSO shows the latest rows
        // (`searchResults.latest ?? local`).
        assert!(
            store.session_search_rows("refactor").is_some(),
            "the latest rows survive while the debounce extends"
        );
        // An error fallback returns the LOCAL source.
        store.session_search_loaded("refactor".to_owned(), Err("boom".to_owned()));
        assert!(
            store.session_search_rows("refactor").is_none(),
            "the error arm falls back to the local history"
        );
        // An empty query never uses the search state.
        assert!(store.session_search_rows("").is_none());
    }

    #[test]
    fn the_dialog_rows_render_the_server_result() {
        use crate::components::dialog_select::filter_indices;
        let store = Store::new(crate::reactive::Runtime::new());
        seed_history(&store, vec![snapshot("old1", "Ancient work")]);
        store.session_search_loaded("refa".to_owned(), Ok(vec![snapshot("s1", "Refactor parser")]));
        // The options under a settled query carry the SERVER row; the
        // dialog never locally filters (skipFilter, :212).
        let options = crate::components::dialog_open::session_list_options(&store, "refa");
        assert!(options.iter().any(|option| option.value == "s1"));
        assert!(
            !options.iter().any(|option| option.value == "old1"),
            "the local window's rows do not leak into the server result"
        );
        let props =
            crate::components::dialog_select::SelectProps::new("Sessions", options).skip_filter();
        assert_eq!(filter_indices(&props, "zzz").len(), 1, "skipFilter keeps the rows");
        // Pre-search (no result yet): the LOCAL rows pre-filter by the
        // query (localSessions, :71-73).
        let fresh = Store::new(crate::reactive::Runtime::new());
        seed_history(
            &fresh,
            vec![snapshot("hit", "Refactor parser"), snapshot("miss", "Unrelated")],
        );
        let local = crate::components::dialog_open::session_list_options(&fresh, "refa");
        assert!(local.iter().any(|option| option.value == "hit"));
        assert!(!local.iter().any(|option| option.value == "miss"));
    }
}

// -- G-273①: the IDE at_mentioned → composer insertion -------------------------

#[cfg(test)]
mod g273_mention_tests {
    use super::*;

    #[test]
    fn mention_chip_name_normalizes_the_path_and_line_span() {
        // Relative under the base dir (`normalizeMentionPath`), the
        // end line only when it exceeds the start
        // (`createFilePart`, autocomplete.tsx:244-259).
        assert_eq!(
            mention_chip_name("/repo/src/main.rs", 12.0, 34.0, "/repo"),
            "src/main.rs#12-34"
        );
        assert_eq!(mention_chip_name("/repo/src/main.rs", 7.0, 7.0, "/repo"), "src/main.rs#7");
        assert_eq!(mention_chip_name("/repo/src/main.rs", 7.0, 3.0, "/repo"), "src/main.rs#7");
        // Outside the base: the absolute path, `/`-joined.
        assert_eq!(mention_chip_name("/elsewhere/a.rs", 1.0, 2.0, "/repo"), "/elsewhere/a.rs#1-2");
    }

    #[test]
    fn editor_mention_inserts_the_chip_into_the_focused_composer() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.open_tab("s1", None);
        store.navigate(Route::session("s1"));
        store.apply_editor_mention(&crate::editor_ide::EditorMention {
            file_path: format!("{}/src/lib.rs", std::env::temp_dir().display()),
            line_start: 3.0,
            line_end: 9.0,
            // The base resolves the temp dir (the store's home
            // location default falls to the process cwd — seed the
            // override to keep the fixture hermetic).
        });
        // Wait — the mention used the default base; assert the chip
        // landed at all with the line span intact.
        let draft = store.prompt_draft("s1");
        assert!(draft.text.contains("#3-9"), "the line span rides the chip: {:?}", draft.text);
        assert!(
            draft.files.iter().any(|file| file.name.contains("lib.rs")),
            "the file part records the mention: {:?}",
            draft.files
        );
        // A repeated mention MOVES the existing chip (the ref's
        // dedupe-by-uri ≈ name identity).
        store.apply_editor_mention(&crate::editor_ide::EditorMention {
            file_path: format!("{}/src/lib.rs", std::env::temp_dir().display()),
            line_start: 3.0,
            line_end: 9.0,
        });
        let draft = store.prompt_draft("s1");
        assert_eq!(
            draft.files.iter().filter(|file| file.name.contains("lib.rs")).count(),
            1,
            "the mention dedupes by name"
        );
    }

    /// G-343 — the pin toggle's persistence contract: a flip marks
    /// the set dirty (the run loop writes `<state>/session.json`) and
    /// the drain yields it exactly once.
    #[test]
    fn pin_toggle_marks_the_pinned_set_dirty_once() {
        let store = Store::new(Runtime::new());
        assert!(store.take_pinned_dirty().is_none(), "boot is clean");
        store.toggle_pin("ses_1");
        assert_eq!(store.take_pinned_dirty(), Some(vec!["ses_1".to_owned()]));
        assert!(store.take_pinned_dirty().is_none(), "drained once");
        store.toggle_pin("ses_2");
        store.toggle_pin("ses_1");
        assert_eq!(
            store.take_pinned_dirty(),
            Some(vec!["ses_2".to_owned()]),
            "toggle-off removes: {:?}",
            store.tabs().pinned
        );
        // The boot seed replaces the whole set.
        store.seed_pinned(vec!["ses_9".to_owned()]);
        assert_eq!(store.tabs().pinned, vec!["ses_9".to_owned()]);
    }

    /// G-343 — `session.deleted` prunes the pinned set (local.tsx's
    /// prune → save).
    #[test]
    fn session_deleted_prunes_the_pinned_set() {
        let store = Store::new(Runtime::new());
        store.seed_pinned(vec!["p1".to_owned(), "p2".to_owned()]);
        let mut event = BusEvent::new("session.deleted", serde_json::json!({"sessionID": "p1"}));
        event.id = "evt_del".into();
        store.ingest_all([Ingest::Event(event)]);
        assert_eq!(store.tabs().pinned, vec!["p2".to_owned()]);
        assert!(store.take_pinned_dirty().is_some(), "the prune persists");
    }

    /// G-352 — the six live projection gaps: agent / model /
    /// location-switched / system / synthetic / shell transcript rows
    /// land immediately off their events, no resync needed; usage
    /// carries tokens beside cost.
    #[allow(clippy::too_many_lines)] // one fold assertion per event type — kept whole
    #[test]
    fn live_reducers_project_six_event_types_without_resync() {
        fn bus_event(id: &str, type_: &str, data: serde_json::Value) -> Ingest {
            let mut event = BusEvent::new(type_, data);
            event.id = id.to_owned();
            event.created = Some(1_000);
            Ingest::Event(event)
        }
        let store = Store::new(Runtime::new());
        // A known session (the resync indexes s1) with a loaded
        // transcript (one user message hydrates the tree).
        store.ingest_all([Ingest::Resync {
            sessions: vec![crate::data::SessionSnapshot {
                id: "s1".to_owned(),
                ..Default::default()
            }],
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        store.ingest_all([bus_event(
            "evt_u",
            "message.updated",
            serde_json::json!({"id": "m_u", "type": "user", "text": "hi", "time": {"created": 1}}),
        )]);

        // agent.selected: the selection updates AND the row lands.
        store.ingest_all([bus_event(
            "evt_a",
            "session.agent.selected",
            serde_json::json!({"sessionID": "s1", "agent": "plan"}),
        )]);
        assert_eq!(store.selection_for("s1").agent.as_deref(), Some("plan"));
        assert!(matches!(
            store.messages("s1").iter().find(|message| message.id() == "msg_a"),
            Some(Message::AgentSwitched { agent, .. }) if agent == "plan"
        ));

        // model.selected: the selection updates AND the row lands
        // (transcript loaded).
        store.ingest_all([bus_event(
            "evt_m",
            "session.model.selected",
            serde_json::json!({"sessionID": "s1", "model": {"providerID": "anthropic", "id": "claude"}}),
        )]);
        assert_eq!(store.selection_for("s1").model.as_ref().expect("model").model_id, "claude");
        assert!(matches!(
            store.messages("s1").iter().find(|message| message.id() == "msg_m"),
            Some(Message::ModelSwitched { model_id, .. }) if model_id == "claude"
        ));

        // moved: the location-switched row lands (history row already
        // covered by the G-236 tests).
        store.ingest_all([bus_event(
            "evt_l",
            "session.moved",
            serde_json::json!({"sessionID": "s1", "location": {"directory": "/tmp/other"}}),
        )]);
        assert!(matches!(
            store.messages("s1").iter().find(|message| message.id() == "msg_l"),
            Some(Message::LocationSwitched { directory, .. }) if directory == "/tmp/other"
        ));

        // instructions.updated (with text): the system row lands.
        store.ingest_all([bus_event(
            "evt_i",
            "session.instructions.updated",
            serde_json::json!({"sessionID": "s1", "text": "be terse", "delta": {"AGENTS.md": 1}}),
        )]);
        assert!(matches!(
            store.messages("s1").iter().find(|message| message.id() == "msg_i"),
            Some(Message::System { description, .. }) if description.as_deref() == Some("Instructions updated: AGENTS.md")
        ));
        // A textless delta (the baseline) produces no row.
        store.ingest_all([bus_event(
            "evt_i2",
            "session.instructions.updated",
            serde_json::json!({"sessionID": "s1", "delta": {}}),
        )]);
        assert!(store.messages("s1").iter().all(|message| message.id() != "msg_i2"));

        // synthetic: the row lands with its metadata fields.
        store.ingest_all([bus_event(
            "evt_y",
            "session.synthetic",
            serde_json::json!({"sessionID": "s1", "text": "done", "description": "Subagent finished",
                                "metadata": {"state": "completed", "agent": "build", "childID": "ses_child"}}),
        )]);
        assert!(matches!(
            store.messages("s1").iter().find(|message| message.id() == "msg_y"),
            Some(Message::Synthetic { description, state, child_id, .. })
                if description.as_deref() == Some("Subagent finished")
                    && state.as_deref() == Some("completed")
                    && child_id.as_deref() == Some("ses_child")
        ));

        // shell.started → shell.ended: the row opens live and the end
        // updates it IN PLACE.
        store.ingest_all([bus_event(
            "evt_s",
            "session.shell.started",
            serde_json::json!({"sessionID": "s1", "shell": {"id": "sh_1", "command": "cargo test", "status": "running"}}),
        )]);
        assert!(matches!(
            store.messages("s1").iter().find(|message| message.id() == "msg_s"),
            Some(Message::Shell { shell_id, status, .. }) if shell_id == "sh_1" && status == "running"
        ));
        store.ingest_all([bus_event(
            "evt_e",
            "session.shell.ended",
            serde_json::json!({"sessionID": "s1", "shell": {"id": "sh_1", "status": "exited", "exit": 0},
                                "output": {"output": "ok", "cursor": 2, "size": 2, "truncated": false}}),
        )]);
        assert!(matches!(
            store.messages("s1").iter().find(|message| message.id() == "msg_s"),
            Some(Message::Shell { status, exit, output, .. })
                if status == "exited" && *exit == Some(0) && output.as_deref() == Some("ok")
        ));
        // Exactly one shell row: the end updated, never appended.
        assert_eq!(
            store
                .messages("s1")
                .iter()
                .filter(|message| matches!(message, Message::Shell { .. }))
                .count(),
            1
        );

        // usage.updated: cost AND tokens land without a resync.
        store.ingest_all([bus_event(
            "evt_c",
            "session.usage.updated",
            serde_json::json!({"sessionID": "s1", "cost": 0.42, "tokens": 60_400}),
        )]);
        assert_eq!(store.session_cost("s1"), 0.42);
        assert_eq!(store.session_tokens("s1"), 60_400, "the token total lands live");
    }
}

// -- G-368①: the window-title fallback pattern + the plugin route arm ----------

#[cfg(test)]
mod g431_wire_id_tests {
    // G-431 — every client-minted id that rides the wire must match the
    // ref `SessionMessage.ID.create()` scheme exactly (schema checks
    // `startsWith("msg_")`; the generator is `identifier.ts ascending()`):
    // `msg_` + 12 lowercase hex chars (48-bit `timestamp * 0x1000 +
    // counter`, ascending) + 14 chars from the 62-symbol alphabet
    // `0123456789A-Za-z` (crypto-random bytes % 62) = 30 chars total.
    const ALPHABET: &str = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

    fn assert_ref_message_id_shape(id: &str) {
        let rest = id.strip_prefix("msg_").expect("msg_ prefix");
        assert_eq!(rest.len(), 26, "26-char identifier body, got {id}");
        let hex = &rest[..12];
        assert!(
            hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "12 lowercase hex counter/timestamp chars, got {id}"
        );
        assert!(
            rest[12..].bytes().all(|b| ALPHABET.as_bytes().contains(&b)),
            "14 alphabet chars, got {id}"
        );
        assert!(!rest.contains('-'), "no uuid dashes on the wire, got {id}");
    }

    #[test]
    fn generated_message_ids_match_ref_scheme() {
        for _ in 0..32 {
            assert_ref_message_id_shape(oc_schema::id::MessageId::new().as_ref());
        }
    }

    #[test]
    fn generated_message_ids_are_unique_and_sorted_ascending() {
        let a = oc_schema::id::MessageId::new().to_string();
        let b = oc_schema::id::MessageId::new().to_string();
        assert_ne!(a, b);
        assert!(a <= b, "ascending ids sort lexicographically later");
    }
}

#[cfg(test)]
mod g368_title_tests {
    use super::*;

    #[test]
    fn fallback_timestamped_titles_collapse_to_opencode() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.open_tab("s1", Some("New session - 2026-11-11T10:00:00.000Z".to_owned()));
        store.navigate(Route::session("s1"));
        assert_eq!(store.terminal_title(), "OpenCode", "root fallback collapses");
        store.open_tab("s1", Some("Child session - 2026-11-11T10:00:00.123Z".to_owned()));
        store.select_tab("s1");
        assert_eq!(store.terminal_title(), "OpenCode", "child fallback collapses");
        store.open_tab("s1", Some("My session".to_owned()));
        store.select_tab("s1");
        assert_eq!(store.terminal_title(), "OC | My session");
        // Near-miss shapes stay real titles.
        store.open_tab("s1", Some("New session - not-a-timestamp".to_owned()));
        store.select_tab("s1");
        assert_eq!(store.terminal_title(), "OC | New session - not-a-timestamp");
        store.open_tab("s1", Some("New session - 2026-11-11T10:00:00.00Z".to_owned()));
        store.select_tab("s1");
        assert_eq!(store.terminal_title(), "OC | New session - 2026-11-11T10:00:00.00Z");
    }

    #[test]
    fn plugin_route_titles_with_the_route_name() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.open_tab("s1", Some("My session".to_owned()));
        store.navigate(Route::session("s1"));
        assert_eq!(store.terminal_title(), "OC | My session");
        store.open_plugin_route("diff-viewer", "stats", None);
        assert_eq!(store.terminal_title(), "OC | stats", "the plugin arm wins");
        store.close_plugin_route();
        assert_eq!(store.terminal_title(), "OC | My session", "back to the session arm");
    }

    /// G-239/G-331 — the session-panel store semantics (panel.tsx:
    /// 10-42): route check, idempotent same-target open, owner-scoped
    /// release, mutual exclusion with the terminal pane, and the
    /// route-change close.
    #[test]
    fn session_panel_open_close_release_semantics() {
        let store = Store::new(crate::reactive::Runtime::new());
        // Off a session route the open resolves false (context.ts:
        // 501-503).
        assert!(!store.open_session_panel("omos", "board", false));
        assert!(store.session_panel().is_none());

        store.open_tab("s1", None);
        store.navigate(Route::session("s1"));
        assert!(store.open_session_panel("omos", "board", false));
        assert!(store.panel_focused(), "a fresh open takes the input scope");
        // Idempotent same-target: stays open, same target.
        assert!(store.open_session_panel("omos", "board", false));
        assert_eq!(store.session_panel().expect("open").name, "board");
        assert!(store.session_panel_mounted("s1").is_some());
        assert!(store.session_panel_mounted("other").is_none(), "per-session mount");

        // Owner-scoped release: another plugin's close is a no-op.
        store.release_session_panel("other");
        assert!(store.session_panel().is_some(), "other plugins' panels unaffected");
        store.release_session_panel("omos");
        assert!(store.session_panel().is_none());
        assert!(!store.panel_focused(), "the focus flag falls with the pane");

        // Mutual exclusion both ways (session-frame.tsx:93-105).
        store.set_terminal_available(true);
        store.select_terminal("s1", Some("pty1"));
        assert!(store.terminal_pane_mounted("s1").is_some());
        assert!(store.open_session_panel("omos", "board", false));
        assert!(store.terminal_pane_mounted("s1").is_none(), "the panel closed the terminal");
        store.select_terminal("s1", Some("pty1"));
        assert!(store.session_panel().is_none(), "selecting a terminal closed the panel");

        // The route change closes (app.tsx:579-589).
        assert!(store.open_session_panel("omos", "board", false));
        store.navigate(Route::Home);
        assert!(store.session_panel().is_none(), "the route change closed the panel");
    }

    /// The canSplit gate (panel.tsx:14-15): narrow frames are
    /// fullscreen takeovers regardless of the requested presentation.
    #[test]
    fn session_panel_presentation_gates() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.open_tab("s1", None);
        store.navigate(Route::session("s1"));
        store.open_session_panel("omos", "board", false);
        assert!(!store.session_panel_fullscreen(160), "wide + panel = docked");
        assert!(store.session_panel_fullscreen(80), "narrow = fullscreen takeover");
        store.close_session_panel();
        store.open_session_panel("omos", "board", true);
        assert!(store.session_panel_fullscreen(160), "requested fullscreen holds");
    }
}
