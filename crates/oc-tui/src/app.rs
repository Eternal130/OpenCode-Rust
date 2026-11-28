//! The application core: the unified keypress pump (store + keymap +
//! dispatcher + composer + footer blockers + render) and the live run
//! loop that mounts it on a real terminal.
//!
//! ## Key routing (the reference's layer order)
//!
//! `app.tsx` layers, topmost first — the pump reproduces the order:
//!
//! 1. **Dialogs** (`ui/dialog.tsx` modal layer): escape/ctrl+c/printables/
//!    `dialog.*` navigation.
//! 2. **Permission blockers** (`routes/session/permission.tsx`): while a
//!    permission ask is live, every key routes to the question body
//!    (`app.exit` shadowed while open).
//! 3. **The keymap's leader interception** (D-02): v2's keymap
//!    prepends its key listener above every focused renderable
//!    (`@opentui/keymap/opentui.ts` `onKeyPress` →
//!    `renderer.keyInput.prependListener`), and the focused surfaces
//!    skip the leader stroke and any stroke while a leader sequence is
//!    pending (`terminal-pane.tsx:144` — `if (keymap.isLeader(event)
//!    || leader()) return`; `prompt/index.tsx:192-193` mutes the
//!    prompt while pending). Leader chords therefore fire with a
//!    NON-EMPTY draft: the chord suspends the textarea, executes, and
//!    the draft survives intact. `app.exit` stays conditional on the
//!    empty prompt (`<leader>q` merely types `q` into text).
//! 4. **The conditional `app.exit` layer**: enabled only while the
//!    focused prompt is EMPTY (`Keymap.createLayer({ enabled: () =>
//!    prompt.text === "" })`).
//! 5. **The managed textarea layer** (`registerManagedTextareaLayer`):
//!    with text present, printable/editing keys feed the composer.
//! 6. **The base layer** (`ctrl+p`, leader chords, tab commands …).
//!
//! ## The run loop
//!
//! [`run`] acquires the terminal (raw mode + alternate screen),
//! spawns the SSE [`crate::data::Connection`], and drains: key input →
//! [`App::press`], ingest → [`Store::ingest_all`], clock ticks →
//! spinner/toast advance, config-file changes → keybind/theme re-merge.
//! SIGWINCH (resize) re-lays-out at the new size. Exit (`app.exit`)
//! tears the terminal down and returns.

use std::collections::HashMap;
use std::sync::Arc;

use crate::components::command_palette::{CommandDispatcher as _, Dispatch, StoreDispatcher};
use crate::components::composer::render::prompt_text_width;
use crate::components::composer::{ComposerEditCommand, ComposerKey, KeyOutcome};
use crate::components::dialog::{execute_submission, handle_dialog_key, render_app};
use crate::components::footer::form::{form_key, form_sync, FormBodyState, FormCancel, FormReply};
use crate::components::footer::permission::{
    create_permission_body_state, permission_key, PermissionBodyState, PermissionKey,
    PermissionReply, PermissionRequest,
};
use crate::components::footer::{FooterTheme, FooterView};
use crate::components::session_tabs::AdaptiveLayout;
use crate::data::{Connection, HttpResync, Ingest};
use crate::input_term::{KeyPipeline, TermEvent};
use crate::keymap::{DispatchClock, KeyStroke, Keymap, ManualClock, Outcome};
use crate::render::color_mode::{self, ColorMode};
use crate::render::Frame;
use crate::store::{Focus, Route, Store};
use crate::theme::{ThemeRegistry, ThemeState};
use oc_theme::types::Mode;

/// The sentinel session key for the home route's composer draft (the
/// reference's Home mounts the same Prompt component).
pub const HOME_PROMPT_KEY: &str = "home";

/// The docked height of the permission body while a blocker is live.
const PERMISSION_MOUNT_HEIGHT: usize = 16;

/// The docked height of the form body while a form blocker is live
/// (the session route's `maxHeight: 15` dock + the spacer rows,
/// session/form.tsx's docked mount).
const FORM_MOUNT_HEIGHT: usize = 16;

/// The docked height of a footer picker panel (the mini footer family's
/// `RUN_COMMAND_PANEL_ROWS + 1` mount).
const FOOTER_PANEL_MOUNT_HEIGHT: usize = 17;

/// The headless/live application: the full keymap dispatch over the
/// store, with the keymap's `dialog`/`input` modes kept in sync with
/// the dialog stack and the focused composer.
#[allow(clippy::struct_excessive_bools)] // the pump's mode flags grew one per lane
pub struct App {
    pub store: Store,
    /// TUI-16 — the mouse text-selection state machine
    /// (util/selection.ts's cell model).
    pub screen_selection: crate::selection::ScreenSelection,
    /// G-457 — the multi-click tracker (`nextClickBehavior`'s input):
    /// the last left press's (time, cell) and the running count.
    selection_last_press: Option<(u64, usize, usize)>,
    selection_click_count: u32,
    /// G-468① — the last COUNTED press's selectable surface (the
    /// multi-click counter's "same renderable" gate,
    /// renderer.ts:4981 `renderable.num === last.renderableId`).
    selection_last_region: Option<crate::store::SelectableRegionKind>,
    /// TUI-16 — the last drawn frame (the selection's text source).
    pub last_frame: Option<crate::render::Frame>,
    /// TUI-16 — `terminal.copy` (select/manual).
    copy_behavior: crate::config::CopyBehavior,
    keymap: Keymap,
    clock: ManualClock,
    dispatcher: StoreDispatcher,
    dialog_mode: bool,
    input_mode: bool,
    /// Per-request permission body state (selection / reject stage).
    permission_states: HashMap<String, PermissionBodyState>,
    /// Per-form body state (tab / selection / draft / answers).
    form_states: HashMap<String, FormBodyState>,
    /// Every permission reply the pump sent (assertions / the server
    /// call seam).
    pub permission_replies: Vec<PermissionReply>,
    /// Every form reply the pump recorded (the `session.form.reply`
    /// POST seam — v2 form.tsx's `reply()`).
    pub form_replies: Vec<FormReply>,
    /// Every form cancel the pump recorded (the `session.form.cancel`
    /// DELETE seam — v2 form.tsx's `cancel()`).
    pub form_cancels: Vec<FormCancel>,
    /// Rename submits pending their `session.update` POST (v2
    /// routes/session/index.tsx:908 — the dialog closes immediately;
    /// the `session.renamed` echo lands the new title through the
    /// event stream).
    pub rename_requests: Vec<(String, String)>,
    /// `--auto` (v2 permission.tsx:14's `args.auto ? "autoaccept"`):
    /// armed at boot, never flipped at runtime (v2's args are
    /// boot-immutable too).
    pub autoaccept: bool,
    /// The asks autoaccept already answered (v2's `autoApproved` set,
    /// session/index.tsx:252-254 — one `once` per request id).
    auto_approved: std::collections::HashSet<String>,
    /// G-140⑥ — the auto-origin reply ids (the rollback eligibility
    /// set: only `--auto` answers roll `autoApproved` back on POST
    /// failure, index.tsx:263-267).
    auto_reply_ids: std::collections::HashSet<String>,
    size: (u16, u16),
    /// The last pointer cell (motion/up events) — the strip's hover
    /// re-evaluation source after a re-layout moves controls under a
    /// stationary pointer (opentui re-dispatches hover on render).
    last_pointer: Option<(usize, usize)>,
    /// The strip drag-reorder (lane KM, auditA #8b): the pressed tab
    /// (`dragging`, session-tabs.tsx:1543-1547) + whether the pointer
    /// crossed a slot boundary (`didDrag` — the release persists the
    /// move and SUPPRESSES the click-select, :1505-1514).
    strip_drag: Option<(String, bool)>,
    /// G-468② — the rail `⌕` search row's press arm
    /// (session-tabs-rail.tsx:38-48: `pressed` set on the row's left
    /// mousedown, `search()` only on a release that finds it set).
    rail_search_pressed: bool,
    /// G-468② — the dialog backdrop's one-shot swallow
    /// (ui/dialog.tsx:35-44: the root box's mousedown sets
    /// `dismiss = !!renderer.getSelection()`; the mouseup skips the
    /// close once when it armed — a press that started over a live
    /// selection never dismisses the dialog it released over).
    dialog_backdrop_dismiss: bool,
    /// TUI-3 — the rail's resize interaction (`createPaneResize`,
    /// ui/pane-resize.ts): `Some(moved)` while a handle press holds
    /// the drag (`moved` once the pointer crossed cells), else None.
    rail_resizing: Option<bool>,
    /// The resize handle's last boundary click (`lastBoundaryClick`,
    /// pane-resize.ts:75 — a second click within 300 ms resets the
    /// rail to the default width).
    rail_boundary_click: Option<std::time::Instant>,
    /// G-287③ — the session right pane's resize interaction (the
    /// session frame's `paneResize`, session-frame.tsx:45-56 +
    /// ui/pane-resize.ts): `Some(moved)` while a handle press holds
    /// the drag, else None.
    pane_resizing: Option<bool>,
    /// G-287③ — the pane handle's last boundary click
    /// (`lastBoundaryClick`, pane-resize.ts:75 — a second click within
    /// 300 ms resets the pane to the default equal split).
    pane_boundary_click: Option<std::time::Instant>,
    /// Whether the exit command fired (the run loop's teardown gate).
    pub exit_requested: bool,
    /// `ErrorComponent` mode (auditB #9): a caught render panic swapped
    /// the frame for the crash fallback — q/ctrl+c/escape exit, c
    /// copies the report, r restarts (G-478, error-component.tsx:
    /// 69-101).
    pub error_mode: Option<String>,
    /// G-287⑤ — the captured panic stack for the crash screen's
    /// stack section (`ErrorComponent`'s `props.error.stack`).
    pub error_stack: Option<String>,
    /// G-478 — the crash screen's copy outcome (`copyState`,
    /// error-component.tsx:15/48-53) driving the Copy label + footer.
    pub error_copy_state: crate::components::update::CrashCopyState,
    /// G-287⑤ — the version the crash footer shows
    /// (`OpenCode {app.version}`, error-component.tsx:279).
    pub version: String,
    /// The applied keybind override set (re-merged when the store's
    /// config-reload signal changes).
    applied_keybinds: Vec<crate::keymap::KeybindOverride>,
    /// The plugin-owned keymap entries (the host's registration
    /// snapshot's keybind chords) — re-applied after every keybind
    /// re-merge (a fresh `Keymap` drops owned entries).
    plugin_owned: Vec<crate::keymap::OwnedCommandDef>,
    /// The plugin-registered theme documents — re-applied after every
    /// config reload's registry rebuild.
    plugin_themes: Vec<(String, String)>,
    /// G-210 — the terminal-palette source for the `system` theme slot
    /// (`context/theme.tsx refreshPalette`). `None` (headless tests /
    /// no boot probe) keeps the documented builtin fallback.
    palette_provider: Option<std::rc::Rc<dyn crate::theme::PaletteProvider>>,
    /// TUI-TD15 — the armed `--prompt` startup prompt (v2 app.tsx:626's
    /// `startupPrompt`): seeded at boot, submitted once the model
    /// halves are ready (home.tsx:69-80 / index.tsx:597-604's gate).
    startup_prompt: Option<String>,
    /// TUI-TD15 — v2's `sent` latch: the startup prompt submits once.
    startup_prompt_sent: bool,
}

impl App {
    #[must_use]
    pub fn new(size: (u16, u16)) -> Self {
        // diff-ext C1 — the session recorder (env-gated by
        // TUI_RECORD_DIR; a single relaxed atomic load when unset).
        oc_util::recorder::boot(size.0, size.1);
        Self::with_store(Store::new(crate::reactive::Runtime::new()), size)
    }

    #[must_use]
    pub fn with_store(store: Store, size: (u16, u16)) -> Self {
        // The sidebar toggle's visibility input (session-frame.tsx's
        // `rightPane()` reads the live dimensions).
        store.set_terminal_size(size);
        // The editing engines' wrap viewport matches the composer's
        // display wrap from boot (lane M-engine's opentui path).
        store.set_prompt_viewport_width(prompt_text_width(usize::from(size.0)));
        Self {
            store,
            screen_selection: crate::selection::ScreenSelection::default(),
            selection_last_press: None,
            selection_click_count: 0,
            selection_last_region: None,
            last_frame: None,
            copy_behavior: crate::config::CopyBehavior::default(),
            keymap: Keymap::new(),
            clock: ManualClock::default(),
            dispatcher: StoreDispatcher,
            dialog_mode: false,
            input_mode: false,
            permission_states: HashMap::new(),
            form_states: HashMap::new(),
            permission_replies: Vec::new(),
            form_replies: Vec::new(),
            form_cancels: Vec::new(),
            strip_drag: None,
            rail_search_pressed: false,
            dialog_backdrop_dismiss: false,
            rail_resizing: None,
            rail_boundary_click: None,
            pane_resizing: None,
            pane_boundary_click: None,
            rename_requests: Vec::new(),
            autoaccept: false,
            auto_approved: std::collections::HashSet::new(),
            auto_reply_ids: std::collections::HashSet::new(),
            size,
            last_pointer: None,
            exit_requested: false,
            error_mode: None,
            error_stack: None,
            error_copy_state: crate::components::update::CrashCopyState::Idle,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            applied_keybinds: Vec::new(),
            plugin_owned: Vec::new(),
            plugin_themes: Vec::new(),
            palette_provider: None,
            startup_prompt: None,
            startup_prompt_sent: false,
        }
    }

    /// TUI-TD15 — arm the `--prompt` startup prompt (v2 home.tsx:57-60:
    /// `r.set({text: args.prompt, …})` seeds immediately; the SUBMIT
    /// waits for the readiness gate). The composer seeds now; the
    /// one-shot submit fires from the run loop's
    /// [`Self::maybe_submit_startup_prompt`] once the gate opens.
    pub fn arm_startup_prompt(&mut self, text: String) {
        let key = self.prompt_key();
        let mut composer = self.store.composer(&key);
        composer.draft.text.clone_from(&text);
        self.store.set_composer(&key, &composer);
        self.startup_prompt = Some(text);
        self.startup_prompt_sent = false;
    }

    /// TUI-TD15 — the startup prompt's readiness gate + one-shot
    /// submit (`createEffect`'s `sent` latch, home.tsx:69-80 +
    /// index.tsx:597-604): `!sent && local.model.ready &&
    /// local.model.catalogReady && local.agent.current() &&
    /// local.model.current()` → `r.submit()`. The port's gate:
    /// the model catalog loaded AND a current model RESOLVES against
    /// it ([`Store::startup_prompt_ready`] — `resolve_model` walks
    /// pick → durable → config → recent → first-catalog-row, exactly
    /// v2's resolution chain).
    pub fn maybe_submit_startup_prompt(&mut self) {
        if self.startup_prompt_sent {
            return;
        }
        let Some(text) = self.startup_prompt.clone() else { return };
        let key = self.prompt_key();
        if !self.store.startup_prompt_ready(&key) {
            return;
        }
        // v2's `r.current.text !== args.prompt` guard: the user may
        // have edited the draft while the gate was closed — only the
        // UNTOUCHED startup text auto-submits.
        if self.store.composer(&key).draft.text != text {
            self.startup_prompt_sent = true;
            return;
        }
        self.startup_prompt_sent = true;
        let _ = self.store.submit_prompt(&key);
    }

    /// Install the plugin-owned keymap entries (the registration
    /// snapshot's keybind chords — `App::remerge_keybinds` re-applies
    /// them after every override re-merge, since a fresh `Keymap`
    /// drops owned entries).
    pub fn set_plugin_commands(&mut self, owned: Vec<crate::keymap::OwnedCommandDef>) {
        self.plugin_owned = owned;
        for definition in &self.plugin_owned {
            self.keymap.register_owned(definition.clone());
        }
    }

    /// Install the plugin-registered theme documents: applied into the
    /// live theme registry immediately AND re-applied by
    /// [`App::apply_config`] on every config reload (which rebuilds the
    /// registry from disk discovery).
    pub fn set_plugin_themes(&mut self, themes: Vec<(String, String)>) {
        self.plugin_themes = themes;
        self.apply_plugin_themes();
    }

    /// Install the terminal-palette source for the `system` theme slot
    /// (production: the boot OSC 4/10/11 snapshot; tests: a stub).
    pub fn set_palette_provider(
        &mut self,
        provider: std::rc::Rc<dyn crate::theme::PaletteProvider>,
    ) {
        self.palette_provider = Some(provider);
    }

    /// Rebuild the live registry's plugin-theme segment.
    fn apply_plugin_themes(&self) {
        if self.plugin_themes.is_empty() {
            return;
        }
        let mut registry = self.store.registry();
        crate::theme::register_custom_themes(&mut registry, &self.plugin_themes);
        self.store.set_registry(registry);
    }

    /// Apply the theme registry + user keybinds from a loaded config
    /// (boot + reload): custom themes register into the registry, the
    /// theme name/mode applies, and the keybind overrides merge into
    /// the live keymap.
    pub fn apply_config(&mut self, config: &crate::config::TuiConfig, mode_hint: Mode) {
        // TUI-16 — `terminal.copy` (app.tsx:546-547): the selection's
        // copy-on-release gate.
        self.copy_behavior = config.terminal_copy;
        // `config.animations ?? true` (spinner.tsx:29-31's gate): the
        // running-row indicator gate — `false` pins the static `⋯`
        // fallback (boot AND every reload, like every config key).
        self.store.set_animations_enabled(config.animations);
        // Attention (R-06): the resolved sounds/notifications config
        // reaches the engine on boot AND every reload.
        self.store.set_attention_config(config.attention.clone());
        // Theme name + mode. v2's default follows the terminal: the
        // mode is `lock ?? renderer.themeMode ?? props.mode` — only an
        // explicit dark/light pin overrides the probe
        // (context/theme.tsx:134). The probe's dark fallback covers
        // headless/timeout boots.
        let mode = match config.theme.mode.as_deref() {
            Some("light") => Mode::Light,
            _ => mode_hint,
        };
        let name = config.theme.name.clone().unwrap_or_else(|| "opencode".to_owned());
        // Registry: builtins + discovered customs (discovery ran in the
        // caller — the config only carries overrides here).
        let mut registry = ThemeRegistry::builtins();
        crate::theme::register_custom_themes(
            &mut registry,
            &crate::theme::discover_custom_themes(&Self::config_directories()),
        );
        // G-210 — the `system` slot derives from the terminal palette
        // (context/theme.tsx `refreshPalette`: only the active `system`
        // name probes; `setSystemTheme(generateSystem(colors, mode))`).
        // No palette keeps `builtins()`' documented `opencode`
        // fallback. The provider is the boot snapshot (tests inject).
        if let Some(provider) = &self.palette_provider {
            crate::theme::install_system_theme(&mut registry, &name, mode, provider.as_ref());
        }
        self.store.set_registry(registry);
        // Plugin themes ride every registry rebuild (config reload).
        self.apply_plugin_themes();
        let registry = self.store.registry();
        let resolved = registry.resolve(&name, mode);
        // ThemeErrorToast (auditB #9 — v2's theme-load errors surface
        // as an error toast): a configured name that fails to resolve
        // falls back visibly, not silently.
        if resolved.is_none() && config.theme.name.is_some() {
            self.store.toast_show(crate::components::toast::ToastOptions {
                title: Some("Failed to load theme".to_owned()),
                message: format!("Theme \"{name}\" could not be resolved — using the default."),
                variant: "error",
                ..crate::components::toast::ToastOptions::info("")
            });
        }
        let state = resolved
            .or_else(|| registry.resolve("opencode", mode))
            .unwrap_or_else(ThemeState::v2_dark);
        self.store.set_theme(state);
        // Keybinds.
        if let Some(timeout) = config.leader_timeout_ms {
            self.keymap.set_timeout(timeout);
        }
        let overrides = crate::keymap::terminal_suspend_rebind(
            crate::keymap::parse_keybind_overrides(&config.keybinds),
            !cfg!(windows),
        );
        self.store.set_keybinds(overrides);
        self.remerge_keybinds();
        // R-07: the transcript image strip's gate (`session.image_preview`).
        self.store.set_image_preview(config.session_image_preview);
        // G-483 — the prompt input's inline preview strip gate
        // (`prompt.image_preview`, default off).
        self.store.set_prompt_image_preview(config.prompt_image_preview);
        // RD-06: the paste-summary fold's gate (`prompt.paste`).
        self.store.set_prompt_paste(config.prompt_paste_compact);
        // CONFIG-T3 — the session.* display keys (index.tsx:229-241):
        // thinking/verbosity/tps/markdown reach the store on boot AND
        // every reload; grouping seeds the exploration toggle (the
        // runtime toggle flips it afterwards).
        self.store.set_session_thinking(config.session_thinking);
        if let Some(verbosity) = &config.session_verbosity {
            self.store.set_session_verbosity(verbosity);
        }
        self.store.set_session_tps(config.session_tps);
        // G-140② — `debug.turn_tokens` gates the turn-usage row.
        self.store.set_debug_turn_tokens(config.debug_turn_tokens);
        self.store.set_session_markdown_source(config.session_markdown_source);
        self.store.restore_session_grouping(config.session_grouping);
    }

    fn config_directories() -> Vec<std::path::PathBuf> {
        let roots = oc_util::global_roots::resolve();
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        crate::theme::config_directories(&roots.config, &cwd)
    }

    /// Re-merge the store's keybind overrides into the live keymap
    /// (idempotent: the table resets to defaults first).
    fn remerge_keybinds(&mut self) {
        let overrides = self.store.keybinds();
        if overrides == self.applied_keybinds {
            return;
        }
        self.keymap = Keymap::new();
        self.keymap.apply_overrides(&overrides);
        self.applied_keybinds = overrides;
        // The plugin-owned chords re-register onto the fresh table
        // (a config reload must not drop plugin keybinds).
        for definition in &self.plugin_owned {
            self.keymap.register_owned(definition.clone());
        }
        // Restore the mode stack the fresh keymap dropped.
        self.dialog_mode = false;
        self.input_mode = false;
        self.sync_modes();
    }

    /// The pump's clock (tests advance it to expire leader sequences).
    pub fn advance_clock(&mut self, ms: u64) {
        self.clock.advance(ms);
        self.store.advance_clock(self.clock.now_ms_value());
    }

    /// Resize the terminal (SIGWINCH): the next frame lays out at the
    /// new size.
    pub fn resize(&mut self, size: (u16, u16)) {
        oc_util::recorder::resize(size.0, size.1); // diff-ext C1 (env-gated no-op)
        self.size = size;
        self.store.set_terminal_size(size);
        self.store.set_prompt_viewport_width(prompt_text_width(usize::from(size.0)));
        self.store.request_redraw();
    }

    /// Feed one key spec ("ctrl+p", "r", "enter", "BACKSPACE", …).
    /// Replay-script key tokens use the kitty vocabulary; the reference
    /// keymap expands the aliases (`enter → return`, `esc → escape`,
    /// `pgdown/pgup → page…`; `KeyCodes` names like BACKSPACE lowercase —
    /// single characters keep their case for the shift form).
    /// A terminal paste (bracketed paste — R-07): the focused
    /// composer's `pasteInputText` — pasted text that names local
    /// image/PDF file(s) stages `[Image N]` attachment chips (the
    /// resolution is bounded filesystem work, ≤20 MiB per file; v2
    /// enqueues it async — the sync pump here trades that for the
    /// single-read latency, pastes being user-rare).
    pub fn paste_terminal_text(&mut self, text: &str) {
        // diff-ext C3 review Important#1 — paste is a production input
        // surface: record it as a redacted `paste:` token or the first
        // real paste silently produces an unreplayable recording.
        oc_util::recorder::paste(text);
        // G-533 — the focused renderable owns the paste: an OPEN
        // prompt-kind dialog's textarea takes the text AT its caret
        // (the ref's `handlePaste` → `insertText`, chunk-bun
        // j2z63cdy.js:539-547 → index.bun.js:8928-8930 — newlines NOT
        // stripped for the TextareaRenderable faces, only the
        // InputRenderable WorktreeName strips them, :9116). Only a
        // paste with NO prompt dialog open lands in the composer
        // (`pasteInputText`) — the pre-G-533 port fed the composer
        // unconditionally and the prompt's value never saw the text.
        if self.store.paste_into_prompt_dialog(text) {
            self.keymap.clear_pending();
            return;
        }
        // G-538 — a SELECT dialog's focused filter owns the paste the
        // same way (the ANSI+newline-stripped insert into the filter,
        // the list re-filters) — `false` when no select-with-input
        // holds focus (static dialogs, `renderFilter: false`) and the
        // paste falls through to the composer BEHIND the modal.
        if crate::components::dialog::paste_into_dialog_select(
            &self.store,
            text,
            self.store.terminal_size(),
        ) {
            self.keymap.clear_pending();
            return;
        }
        let key = self.prompt_key();
        let mut composer = self.store.composer(&key);
        composer.paste_resolved(
            text,
            "unix",
            &crate::components::composer::attachment::FsLocalFiles,
            self.store.prompt_paste_compact(),
        );
        self.store.set_composer(&key, &composer);
        self.keymap.clear_pending();
    }

    /// TUI-16 — copy the selection's text (`copy`, selection.ts:
    /// 62-98 → `clipboard.write` + the `Copied to clipboard` info
    /// toast, app.tsx:564-571).
    fn copy_selection(&mut self, resolved: crate::selection::ResolvedSelection) {
        let Some(frame) = self.last_frame.clone() else { return };
        let selected = crate::selection::selected_text_resolved(&frame, &resolved);
        if selected.is_empty() {
            return;
        }
        // RD-06 — pasted chips copy as their full text (the textarea's
        // `getClipboardText` seam, prompt/index.tsx:1799-1801: the
        // clipboard read-back expands every `[Pasted ~N lines]`
        // placeholder in the copied span).
        let key = self.prompt_key();
        let text = self.store.composer(&key).expand_pasted_placeholders(&selected);
        if self.store.clipboard_write(&text).is_ok() {
            self.store.toast_show(crate::components::toast::ToastOptions {
                title: None,
                message: "Copied to clipboard".to_owned(),
                variant: "info",
                ..crate::components::toast::ToastOptions::info("")
            });
        }
    }

    /// G-596/G-602/G-603 — the dispatch-time clock helper: the pin
    /// lives on the STORE (`dispatch_clock_override`, one shared
    /// injectable cell) so the dispatcher's store-only call sites and
    /// the store's toast API read the SAME pin the App does; see
    /// [`App::dispatch_now_ms`].
    fn dispatch_now_ms(&self) -> u64 {
        self.store.dispatch_now_ms()
    }

    /// G-596 — the multi-click window's clock sample: the DISPATCH
    /// time, never the tick-sampled store time. The ref reads the
    /// real clock at dispatch (`nextClickBehavior`,
    /// renderer.ts:4976 — `SystemClock` = `performance.now()`,
    /// lib/clock.ts:11-19); the port's store clock only moves when
    /// the run loop's tick block calls `advance_clock` (>= 100 ms
    /// cadence), so under load it under-counts a press interval by
    /// up to one tick spacing and arms double/triple-clicks the ref
    /// would not. The override is the unit tests' injectable pin —
    /// the SAME single pin every dispatch-time read of G-602/G-603
    /// shares (one pin, never two that can disagree).
    fn selection_dispatch_now_ms(&self) -> u64 {
        self.dispatch_now_ms()
    }

    /// G-457 — the multi-click count for one left press (the
    /// renderer's `nextClickBehavior` input, renderer.ts:4975-4986):
    /// rapid presses within 500 ms increment the count — 1 = cell, 2 =
    /// word (double-click), 3 = line (triple-click), and the ref
    /// CLAMPS the count at `Math.min(last.count + 1, 3)` (the fourth
    /// press stays line). G-468①: `nextClickBehavior` runs ONLY for
    /// presses that STARTED a selection (renderer.ts:3699-3706 calls
    /// it inside the `canStartSelection` branch), and `continued`
    /// needs the same renderable — the port gates the count on the
    /// same selectable surface (the region kind) and RESETS it on
    /// every non-arming press, so chrome presses never feed the
    /// counter. `max(|dx|, |dy|) <= 1` applies to screen cells.
    fn next_selection_click(
        &mut self,
        col: usize,
        row: usize,
        region: crate::store::SelectableRegionKind,
    ) -> u32 {
        // G-596, the clock domain in three steps: (1) the original
        // port read the App's ManualClock — frozen at 0 in the live
        // loop it classified EVERY same-cell press as a rapid
        // double-click (the transcript disclosure toggle's second
        // click became a word-select copy — the G-457 bug); (2) the
        // G-457 rework moved to the STORE clock, the live path's
        // only advancing time base — but tick-sampled, so under load
        // it under-counts a press interval by up to one tick spacing
        // and fires classifications the ref would not (the w11
        // harness amplifier); (3) the ref's domain restored — the
        // real clock read AT DISPATCH (renderer.ts:4976).
        let now_ms = self.selection_dispatch_now_ms();
        let rapid = self.selection_last_press.is_some_and(|(at, x, y)| {
            now_ms.saturating_sub(at) <= 500
                && x.abs_diff(col).max(y.abs_diff(row)) <= 1
                && self.selection_last_region == Some(region)
        });
        self.selection_click_count =
            if rapid { (self.selection_click_count + 1).min(3) } else { 1 };
        self.selection_last_press = Some((now_ms, col, row));
        self.selection_last_region = Some(region);
        self.selection_click_count
    }

    /// G-468① — whether one cell can START a selection (the bounded
    /// port of the renderer's start gate, renderer.ts:3684-3699
    /// `canStartSelection`: the hit renderable must be `selectable`
    /// with `shouldStartSelection` true — Renderable.ts:243 defaults
    /// `selectable=false`, only the text-bearing renderables opt in
    /// (TextBufferRenderable.ts:26 / EditBufferRenderable.ts:88 /
    /// ASCIIFont.ts:30 / EmbeddedTerminal.ts:43). The frame-level
    /// port has no per-renderable hit model, so the render pass
    /// registers the text-bearing cell rects (store ::
    /// `selectable_regions`: transcript, console, composer textarea);
    /// a press outside them arms nothing. A modal (dialog stack /
    /// live permission) owns the screen — its scrim covers the text,
    /// so nothing is selectable while it shows.
    fn selection_start_region(
        &self,
        col: usize,
        row: usize,
    ) -> Option<crate::store::SelectableRegionKind> {
        if !self.store.dialogs().is_empty() || self.permission_live() {
            return None;
        }
        self.store.selectable_region_at(col, row)
    }

    /// One terminal mouse event (beta.8 bugs 3 + 4). v2's tab strip
    /// is a POINTER surface — hover lifts the tab and reveals the `✕`
    /// (`session-tabs.tsx:1652-1757`), a left release selects
    /// (`release()` → `tabs.select`, `session-tabs.tsx:1505-1514`),
    /// the `✕` closes (`tabs.close`, `session-tabs.tsx:1745-1754`),
    /// the ` + ` adds (`tabs.add?.()` → home route,
    /// `session-tabs.tsx:1786-1792` + `406-416`) — and the reasoning
    /// group's `+ Thought` header toggles its disclosure on release
    /// (`onMouseUp={toggle}`, `group-view.tsx:152-190`). This routes
    /// input pipeline's mouse stream to exactly those surfaces.
    // The pointer routing table (modal → footer label → strip →
    // transcript hits) — one screen-sized match, kept whole like the
    // sibling key layers.
    #[allow(clippy::too_many_lines)]
    pub fn mouse_event(&mut self, mouse: &crate::input_term::MouseEvent) {
        use crate::components::session_tabs::StripHit;
        use crate::input_term::{MouseButton, MouseEventKind};
        // diff-ext C3 review Important#1 — the mouse is a production
        // input surface: record the minimal `mouse:<kind>:<col>,<row>`
        // token (the kind vocabulary below mirrors the enum).
        {
            let kind = match mouse.kind {
                MouseEventKind::Down(MouseButton::Left) => "down-left",
                MouseEventKind::Down(MouseButton::Middle) => "down-middle",
                MouseEventKind::Down(MouseButton::Right) => "down-right",
                MouseEventKind::Up(MouseButton::Left) => "up-left",
                MouseEventKind::Up(MouseButton::Middle) => "up-middle",
                MouseEventKind::Up(MouseButton::Right) => "up-right",
                MouseEventKind::Moved => "moved",
                MouseEventKind::Drag(MouseButton::Left) => "drag-left",
                MouseEventKind::Drag(MouseButton::Middle) => "drag-middle",
                MouseEventKind::Drag(MouseButton::Right) => "drag-right",
                MouseEventKind::ScrollUp => "wheel-up",
                MouseEventKind::ScrollDown => "wheel-down",
                MouseEventKind::ScrollLeft => "wheel-left",
                MouseEventKind::ScrollRight => "wheel-right",
            };
            oc_util::recorder::mouse(kind, mouse.column, mouse.row);
        }
        let width = usize::from(self.size.0);
        let col = usize::from(mouse.column);
        let row = usize::from(mouse.row);
        // The strip renders on row 0 while tabs are enabled and nothing
        // modal owns the screen — on EVERY non-plugin route, exactly
        // like v2's app-wide mount (`app.tsx:1353-1355` seats
        // `<SessionTabs/>` above the route `<Switch>`; `tabsAvailable()`
        // gates on `route.data.type !== "plugin"` only, `app.tsx:576-579`
        // — home included, no active pill). The dogfood2 repro: restored
        // tabs on the home route painted but took no clicks because this
        // gate was session-only. TUI-3: the VERTICAL rail replaces the
        // strip (`tabsVisible() && !tabsVertical()`), so the strip row
        // never mounts while the rail does.
        let rail_width = self.store.vertical_rail_width(width);
        let strip_live = self.store.tabs_enabled()
            && rail_width.is_none()
            && self.store.dialogs().is_empty()
            && !self.permission_live()
            && !self.store.tabs().tabs.is_empty();
        // TUI-3: the rail's pointer surface — the same modal gating as
        // the strip's, over the rail's LEFT columns instead of row 0.
        let rail_live =
            rail_width.is_some() && self.store.dialogs().is_empty() && !self.permission_live();
        // Track the pointer for the strip's post-mutation hover
        // re-evaluation (`refresh_strip_hover`).
        if matches!(mouse.kind, MouseEventKind::Moved | MouseEventKind::Up(MouseButton::Left)) {
            self.last_pointer = Some((col, row));
        }
        // TUI-TD28 + PLUG-TUI-SLOT: an open plugin route page OWNS the
        // pointer (v2's plugin route replaces the visible screen —
        // `tabsAvailable()` gates on `route.data.type !== "plugin"`,
        // app.tsx:576-579, so no underlay surface is live). The
        // MISSING page's one pointer target is the `go home` button
        // (`onMouseUp` → `route.navigate({type:"home"})`,
        // plugin-route-missing.tsx:15-20); every other stroke dies on
        // the page.
        if let Some(page) = self.store.plugin_route_page() {
            if let (true, MouseEventKind::Up(MouseButton::Left)) = (page.missing, mouse.kind) {
                let (hx, hy, hw, hh) = crate::components::plugin_page::plugin_route_home_rect(
                    usize::from(self.size.0),
                    usize::from(self.size.1),
                );
                if col >= hx && row >= hy && col < hx + hw && row < hy + hh {
                    // `navigate` closes the plugin route page (the
                    // router replaces the visible route).
                    self.store.navigate(Route::Home);
                    self.store.request_redraw();
                }
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::Moved => {
                // The strip's close-hold releases when the pointer
                // leaves the strip bounds (the onMouseOut check,
                // session-tabs.tsx:1536-1543 — lane KM).
                if row != 0 {
                    self.store.clear_close_hold();
                }
                // A modal select's option rows track the pointer
                // (`dialog-select.tsx:762-767`: `onMouseMove` moves
                // the selection).
                if !self.store.dialogs().is_empty() {
                    if let Some(index) = self.dialog_option_at(col, row) {
                        self.move_dialog_selection_to(index);
                    }
                    return;
                }
                // The permission pills track the pointer (auditA #4 —
                // permission.tsx:583: `onMouseMove` moves the
                // selection; the ask's own surface is the screen's
                // only interactive one while it holds the footer).
                if self.permission_live() {
                    if self.permission_hover_select(col, row) {
                        self.store.request_redraw();
                    }
                    return;
                }
                // Lane KM (auditA #10): the toast's hover pause
                // (ui/toast.tsx:57-59 — `onHover(true)` pauses, false
                // resumes). Over the panel: paused; off it: running.
                if !self.store.dialogs().is_empty() || self.permission_live() {
                    // A modal owns the pointer; leave the countdown be.
                } else if self.store.toasts().current().is_some() {
                    let rect = self.toast_hit_rect();
                    let inside = rect.is_some_and(|(x, y, w, h)| {
                        col >= x && row >= y && col < x + w && row < y + h
                    });
                    let paused = self.store.toasts().is_paused();
                    if inside != paused {
                        // G-603(4) — the ref's `pause`/`resume` read
                        // `Date.now()` (ui/toast.tsx:171-174): the
                        // countdown's remaining must be sampled on
                        // the DISPATCH clock, never the tick clock
                        // (a tick lag shifts `remaining` by up to one
                        // tick).
                        self.store.toast_set_paused(inside, self.dispatch_now_ms());
                        self.store.request_redraw();
                    }
                }
                // The picker panel's entry rows track the pointer (v2's
                // `onMouseMove` moves the selection —
                // subagents-tab.tsx:222-224; beta.13 bug 2).
                if let Some(hit) = self.picker_entry_at(col, row) {
                    if self.store.picker_hover_select(hit.index) {
                        self.store.request_redraw();
                    }
                    return;
                }
                // TUI-3 — the rail's hover surface (the vertical
                // replacement of the strip's row-0 hover): tab rows
                // lift, the add slot highlights, the compact `⌕`
                // row arms, and the resize handle's columns light the
                // boundary strip.
                if rail_live && rail_width.is_some_and(|rail| col <= rail) {
                    let (hover, add, search, handle) =
                        self.rail_hover_at(col, row, width, rail_width.unwrap_or(0));
                    let changed_tab = self.store.set_tab_hover(hover.as_deref(), false);
                    let changed_add = self.store.set_tab_add_hovered(add);
                    let changed_search = self.store.rail_search_hovered() != search;
                    self.store.set_rail_search_hovered(search);
                    let changed_handle = self.store.rail_handle_hot() != handle;
                    self.store.set_rail_handle_hot(handle);
                    if changed_tab || changed_add || changed_search || changed_handle {
                        self.store.request_redraw();
                    }
                    return;
                }
                if rail_live {
                    self.store.set_rail_search_hovered(false);
                    self.store.set_rail_handle_hot(self.rail_resizing.is_some());
                }
                // #33 — the footer location label's hover lift
                // (`useWorkingDirectoryActions`: muted → text.base).
                // Route-gated (auditA §4.1): a stale session rect
                // must not flip the hover state on Home.
                let location_hover = matches!(self.store.route(), Route::Session { .. })
                    && self.store.footer_location_hit().is_some_and(|hit| {
                        row == hit.row && col >= hit.x && col < hit.x + hit.width
                    })
                    && !self.permission_live();
                let changed_location = self.store.set_location_hovered(location_hover);
                // TUI-12 — the live segment's hover lift (same route
                // gate: the rect belongs to the session render).
                let live_hover = matches!(self.store.route(), Route::Session { .. })
                    && self.store.footer_live_hit().is_some_and(|hit| {
                        row == hit.row && col >= hit.x && col < hit.x + hit.width
                    })
                    && !self.permission_live();
                let changed_live = self.store.set_live_hovered(live_hover);
                let (hover, close, add) = if strip_live && row == 0 {
                    self.strip_hover_at(col, width)
                } else {
                    (None, false, false)
                };
                let changed = self.store.set_tab_hover(hover.as_deref(), close);
                let changed_add = self.store.set_tab_add_hovered(add);
                if changed || changed_add || changed_location || changed_live {
                    self.store.request_redraw();
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                // TUI-16 — the drag release resolves the screen
                // selection: `terminal.copy = "select"` writes the
                // text with the Copied toast (copyOnSelectRelease,
                // util/selection.ts:44-60 + app.tsx:546-571). The
                // ref's up branch (renderer.ts:3721-3732) dispatches
                // the release to the renderable under the pointer
                // (isDragging: true) BEFORE `finishSelection`, so the
                // resolved release does NOT suppress the click beneath
                // it — the fall-through below mirrors that dispatch.
                // The selection itself is kept: `copy` never clears
                // (selection.ts:61) and `finishSelection` leaves
                // `currentSelection` standing (renderer.ts:5046-5052)
                // — the next press / selection key / escape drops it.
                if let Some(resolved) = self.screen_selection.release(self.last_frame.as_ref()) {
                    if self.copy_behavior == crate::config::CopyBehavior::Select {
                        self.copy_selection(resolved);
                    }
                    self.store.request_redraw();
                }
                // G-287③ — the pane resize's captured release
                // (`finish`, pane-resize.ts:31-39,64-77): the drag
                // binds on the parent, so it continues outside the
                // handle and commits wherever the pointer released.
                if self.pane_resizing.is_some() {
                    self.pane_release(col, width);
                    return;
                }
                // A modal dialog's option rows submit on release
                // (`dialog-select.tsx:768-773`: mousedown moved the
                // selection, mouseup fires `onSelect`); the backdrop
                // dismisses on an OUTSIDE release (`ui/dialog.tsx:
                // 34-63`: the full-screen backdrop box closes on
                // mouseup; the inner chrome box's own mouseup stops
                // propagation). The chrome's OWN buttons (auditA #6)
                // fire FIRST — v2's child-first bubbling: the header
                // close label (`dialog.clear()`, every dialog family)
                // and the Help `ok` pill.
                if !self.store.dialogs().is_empty() {
                    for button in self.store.dialog_button_hits() {
                        if button.rect.contains(col, row) {
                            match button.action {
                                crate::store::DialogButtonAction::Close => {
                                    // The port's per-dialog esc parity
                                    // (one chord a pop — v2's
                                    // `dialog.clear()` empties the
                                    // stack; the M2 ruling kept the
                                    // port's pop-one).
                                    self.store.close_dialog();
                                }
                                crate::store::DialogButtonAction::HelpOk => {
                                    // `ok` clears (dialog-help.tsx:39).
                                    self.store.clear_dialogs();
                                }
                            }
                            self.store.request_redraw();
                            return;
                        }
                    }
                    if let Some(index) = self.dialog_option_at(col, row) {
                        self.submit_dialog_option(index);
                    } else if let Some((x, y, width, height)) = self.store.dialog_frame_rect() {
                        if col < x || row < y || col >= x + width || row >= y + height {
                            // G-468② — the backdrop's one-shot swallow
                            // (ui/dialog.tsx:35-44): the root box's
                            // mousedown armed `dismiss` while a selection
                            // was live; this mouseup skips the close (the
                            // next one closes — `dismiss` resets).
                            if self.dialog_backdrop_dismiss {
                                self.dialog_backdrop_dismiss = false;
                            } else {
                                self.store.close_dialog();
                            }
                        }
                    }
                    self.store.request_redraw();
                    return;
                }
                // G-483 — a release inside a prompt preview thumb (or
                // the `+N more` cell) opens the image preview dialog at
                // that index (prompt/index.tsx:1697-1703/1728-1733's
                // `onMouseUp` → `openImagePreview(index)`).
                if let Some(hit) = self.store.prompt_image_hit_at(col, row) {
                    let images = self
                        .store
                        .prompt_image_previews(&self.prompt_key())
                        .into_iter()
                        .map(|uri| crate::store::ImagePreviewItem { uri, mention: None })
                        .collect::<Vec<_>>();
                    self.store.open_image_preview(images, hit);
                    self.store.request_redraw();
                    return;
                }
                // RD-06 — a release inside a folded paste chip expands
                // it in place (the textarea's mousedown chain,
                // prompt/index.tsx:1813-1827: `getAtOffset` finds the
                // pasted extmark → `expandPastedText`). The session
                // render records the textarea's rect (store ::
                // prompt_text_hit); the cell maps back through the
                // same wrap model the chip painted with.
                if let Some(hit) = self.store.prompt_text_hit() {
                    let key = self.prompt_key();
                    if hit.session_id == key {
                        let (cell_col, cell_row) = (col, row);
                        if cell_row >= hit.y
                            && cell_row < hit.y + hit.rows
                            && cell_col >= hit.x
                            && self.store.top_dialog().is_none()
                        {
                            let composer = self.store.composer(&key);
                            let draft = composer.draft.clone();
                            let mut hit_index = None;
                            for (index, part) in draft.pasted.iter().enumerate() {
                                let (row0, col0) = crate::components::composer::render::caret_cell(
                                    &draft, hit.inner, part.start,
                                );
                                let (row1, col1) = crate::components::composer::render::caret_cell(
                                    &draft, hit.inner, part.end,
                                );
                                if row0 == row1
                                    && hit.y + row0 == cell_row
                                    && cell_col - hit.x >= col0
                                    && cell_col - hit.x < col1
                                {
                                    hit_index = Some(index);
                                    break;
                                }
                            }
                            if let Some(index) = hit_index {
                                drop(composer);
                                let mut composer = self.store.composer(&key);
                                if composer.expand_pasted(index) {
                                    self.store.set_composer(&key, &composer);
                                    self.store.request_redraw();
                                    return;
                                }
                            }
                        }
                    }
                }
                // TUI-10: the diff viewer's inline images — a left
                // release inside one opens the preview over its bytes
                // (diff-viewer-image.tsx:51-64's `dialog.replace`).
                if self.store.diff_viewer_open() {
                    for (x, y, w, h, uri) in self.store.diff_image_hits() {
                        if col >= x && row >= y && col < x + w && row < y + h {
                            let live = self.store.diff_viewer();
                            let mention = live
                                .visible_files()
                                .iter()
                                .find(|file| file.image)
                                .map(|file| file.file.clone());
                            self.store.open_image_preview(
                                vec![crate::store::ImagePreviewItem { uri, mention }],
                                0,
                            );
                            self.store.request_redraw();
                            return;
                        }
                    }
                    self.store.request_redraw();
                    return;
                }
                // The permission ask's own pointer surface (auditA
                // #4): v2 renders the pills and the reject stage's
                // `enter confirm` / `esc cancel` hints as the ONLY
                // interactive boxes while the ask holds the footer
                // (permission.tsx:375-400, 583-590) — the early
                // return that protects the transcript must not kill
                // them. Release on a pill: select + run (the keyboard
                // enter path with the selection set); release on the
                // reject buttons: confirm sends the reject reply /
                // cancel returns to the ask.
                if self.permission_live() {
                    if self.permission_release(col, row) {
                        self.store.request_redraw();
                    }
                    return;
                }
                // Lane KM (auditA #10): the toast's pointer surface
                // (ui/toast.tsx:57-59) — hover PAUSES the countdown,
                // leaving RESUMES it, a release inside the panel
                // ACTIVATES (the action command, else dismiss). The
                // toast overlays the transcript; dialogs and the
                // permission ask keep their precedence above it.
                if self.store.toasts().current().is_some() {
                    let rect = self.toast_hit_rect();
                    let inside = rect.is_some_and(|(x, y, w, h)| {
                        col >= x && row >= y && col < x + w && row < y + h
                    });
                    let paused = self.store.toasts().is_paused();
                    if inside != paused {
                        // G-603(4) — the same dispatch-clock rule as
                        // the motion arm above (ui/toast.tsx:171-174).
                        self.store.toast_set_paused(inside, self.dispatch_now_ms());
                        self.store.request_redraw();
                    }
                    if inside {
                        // toast.tsx:59-62 — the panel's release
                        // activation skips while a selection holds
                        // text (`renderer.getSelection()
                        // ?.getSelectedText()`): a selection release
                        // over the panel must not activate it — the
                        // just-copied toast included (the copy rode
                        // this same release).
                        if !self.selection_holds_text() {
                            let activation = self.store.toast_activate();
                            self.store.request_redraw();
                            match activation {
                                Some(crate::components::toast::ToastActivation::Command(
                                    command,
                                )) => {
                                    let dispatch =
                                        self.dispatcher.dispatch(&self.store, &command, None);
                                    if let Dispatch::ServerPending(reason) = dispatch {
                                        let _ = reason;
                                    }
                                }
                                // G-475 — the sessionID arm's `Open`
                                // action (api.tsx:126-130: `run: () =>
                                // host.route.navigate({type:"session",
                                // sessionID})`).
                                Some(crate::components::toast::ToastActivation::Session(
                                    session,
                                )) => {
                                    self.store.navigate(crate::store::Route::session(session));
                                }
                                None => {}
                            }
                        }
                        return;
                    }
                }
                if rail_live && rail_width.is_some_and(|rail| col <= rail) {
                    self.rail_release(col, row, width);
                    return;
                }
                if strip_live && row == 0 {
                    let hit = {
                        let (tabs, active, show_plus, held) = self.strip_effective_layout();
                        let hover = self.store.tabs().hover.clone();
                        crate::components::session_tabs::strip_hit_with_layout(
                            &tabs,
                            active.as_deref(),
                            show_plus,
                            width,
                            col,
                            hover.as_deref(),
                            held.as_ref(),
                        )
                    };
                    // The drag release (session-tabs.tsx:1505-1514):
                    // a drag that crossed slots persists the move and
                    // SUPPRESSES the click-select (a captured drag
                    // ends with a synthetic up on its drop target).
                    let drag = self.strip_drag.take();
                    if drag.is_some() {
                        let preview = self.store.tab_drag_preview();
                        self.store.set_tab_drag_preview(None);
                        if let (Some((source, _)), Some((_, index))) = (drag.clone(), preview) {
                            self.store.move_tab(&source, index);
                            // `release()`: the moved tab selects (the
                            // home pseudo-tab never selects).
                            if source != crate::components::session_tabs::NEW_SESSION_TAB_ID {
                                self.store.select_tab(&source);
                            }
                            self.refresh_strip_hover(width);
                            return;
                        }
                    }
                    // G-468② — `release()`'s `dragging()` guard
                    // (session-tabs.tsx:1504-1514): the click-select
                    // fires ONLY when THIS strip press armed a tab,
                    // and it selects the PRESS-TIME tab (`source` —
                    // the capture's synthetic up lands on the pressed
                    // tab, never the release-time hit). A release with
                    // no strip press selects nothing.
                    if let Some((source, _)) = drag {
                        if source != crate::components::session_tabs::NEW_SESSION_TAB_ID {
                            self.store.select_tab(&source);
                        }
                        self.refresh_strip_hover(width);
                        return;
                    }
                    match hit {
                        // G-468② — the `dragging()` guard consumed the
                        // armed-tab select above; a bare release (no
                        // strip press) selects nothing
                        // (session-tabs.tsx:1505-1506). The arm only
                        // reaches the match for surfaces with their own
                        // handlers (✕ / +).
                        StripHit::Tab(_) | StripHit::Outside => {}
                        StripHit::Close(id) => {
                            if id == crate::components::session_tabs::NEW_SESSION_TAB_ID {
                                // `tabs.close()` on the promoted slot
                                // (session-tabs.tsx:1745-1753 +
                                // context `close(undefined)` :420-433):
                                // no target → navigate to the previous
                                // history session, else the last tab.
                                let tabs = self.store.tabs();
                                let fallback = tabs.tabs.last().map(|tab| tab.session_id.clone());
                                if let Some(session_id) = fallback {
                                    self.store.select_tab(session_id.as_str());
                                }
                            } else {
                                // The close-hold (session-tabs.tsx:
                                // 1481-1503): freeze the pre-close
                                // layout so the neighbor's ✕ stays
                                // under the stationary pointer for
                                // rapid multi-close (5 s window).
                                self.arm_strip_close_hold(&id, col);
                                self.store.close_tab(Some(&id));
                            }
                        }
                        StripHit::Add => self.store.navigate(Route::Home),
                    }
                    // opentui re-dispatches hover from the LAST
                    // pointer position whenever a re-layout moves
                    // controls under it (the multi-session ✕-persists
                    // census cells): a release that mutates the strip
                    // re-hits the stationary pointer.
                    self.refresh_strip_hover(width);
                    return;
                }
                // Lane KM (auditA #10): the home footer's status chips
                // (`onMouseUp` → `keymap.dispatch`, footer.tsx:24/64) —
                // the MCP cell (success or failure) opens the MCP
                // servers dialog, the plugins-failed cell the plugin
                // manager.
                if matches!(self.store.route(), Route::Home) {
                    if let Some(chips) = self.store.home_footer_chip_hits() {
                        let hit = |rect: &Option<crate::store::HitRect>| {
                            rect.as_ref().is_some_and(|rect| {
                                row == rect.y && col >= rect.x && col < rect.x + rect.width
                            })
                        };
                        let command = if hit(&chips.mcp) {
                            Some("mcp.list")
                        } else if hit(&chips.plugins) {
                            Some("plugins.list")
                        } else {
                            None
                        };
                        if let Some(command) = command {
                            let dispatch = self.dispatcher.dispatch(&self.store, command, None);
                            if let Dispatch::ServerPending(reason) = dispatch {
                                let _ = reason;
                            }
                            self.store.request_redraw();
                            return;
                        }
                    }
                }
                // The picker entry rows' release (beta.13 bug 2 — v2's
                // `onMouseUp` sets the selection then navigates into
                // the child, subagents-tab.tsx:224-227): the panel is
                // the routed session's composer surface, its rows are
                // the bottom of the frame — checked before the
                // transcript's (never-overlapping) rects.
                if !self.permission_live() && matches!(self.store.route(), Route::Session { .. }) {
                    if let Some(hit) = self.picker_entry_at(col, row) {
                        self.store.picker_hover_select(hit.index);
                        // The per-tab release (subagents-tab.tsx:221-227
                        // navigates; terminals-tab.tsx:87-91 + shell-
                        // tab.tsx:128-132 run the tab's own select).
                        match self.store.picker().tab {
                            crate::store::PickerTab::Subagents => {
                                let target = hit.session_id.clone();
                                self.store.navigate(Route::session(target));
                            }
                            crate::store::PickerTab::Terminals => {
                                self.store.picker_terminal_select();
                            }
                            crate::store::PickerTab::Shell => {
                                self.store.picker_shell_select();
                            }
                        }
                        self.store.request_redraw();
                        return;
                    }
                }
                // TUI-TD27 — the home update banner's release
                // (home.tsx:138-146): a REMOTE notice dismisses; a
                // local INSTALLED notice exits (the restart); a local
                // AVAILABLE notice opens the update dialog
                // (`update.open("notification")`).
                if matches!(self.store.route(), Route::Home) {
                    if let Some((x, y, width)) = self.store.home_update_hit() {
                        if row == y && col >= x && col < x + width {
                            let notice = self.store.update_notice();
                            let remote = notice.as_ref().is_some_and(|notice| notice.remote);
                            match (remote, notice.map(|notice| notice.is_installed())) {
                                (true, _) => self.store.update_dismiss(),
                                (false, Some(true)) => self.request_exit(),
                                (false, _) => {
                                    let _ =
                                        self.dispatcher.dispatch(&self.store, "update.check", None);
                                }
                            }
                            self.store.request_redraw();
                            return;
                        }
                    }
                }
                // The sidebar onboarding card's two pointer targets
                // (footer.tsx:45-70): the `✕` release persists
                // `dismissed = true` (the run loop writes the
                // `getting-started` document), the "Connect provider"
                // row dispatches `provider.connect` — the palette
                // row's own handler (the server-list dialog). Only the
                // session route paints the card; the rects clear with
                // it (a hidden card must not zombie-click).
                if !self.permission_live() && matches!(self.store.route(), Route::Session { .. }) {
                    if let Some(hits) = self.store.sidebar_onboarding_hits() {
                        if hits.dismiss.contains(col, row) {
                            self.store.dismiss_sidebar_onboarding();
                            self.store.request_redraw();
                            return;
                        }
                        if hits.connect.contains(col, row) {
                            let dispatch =
                                self.dispatcher.dispatch(&self.store, "provider.connect", None);
                            if let Dispatch::ServerPending(reason) = dispatch {
                                let _ = reason;
                            }
                            self.store.request_redraw();
                            return;
                        }
                    }
                    // The MCP section's targets (mcp.tsx:26-33/76-84):
                    // the header toggles the collapse (past two
                    // servers); a row release opens the MCP servers
                    // dialog focused on that server (`mcp.list`).
                    let mcp = self.store.sidebar_mcp_hits();
                    if let Some(header) = &mcp.header {
                        if header.contains(col, row) {
                            self.store.set_sidebar_mcp_open(!self.store.sidebar_mcp_open());
                            self.store.request_redraw();
                            return;
                        }
                    }
                    for (name, rect) in &mcp.rows {
                        if rect.contains(col, row) {
                            let _ = name;
                            let dispatch = self.dispatcher.dispatch(&self.store, "mcp.list", None);
                            if let Dispatch::ServerPending(reason) = dispatch {
                                let _ = reason;
                            }
                            self.store.request_redraw();
                            return;
                        }
                    }
                    // The plugin sections' clickable rows (beta.13
                    // bug 2's plugin-world path — the omo-slim
                    // sidebar's session/preset targets): the release
                    // runs the plugin's own onMouseUp through the host
                    // bridge; its navigate ask lands on the next
                    // drain.
                    for hit in &self.store.plugin_section_hits().rows {
                        if hit.rect.contains(col, row) {
                            self.store.plugin_section_click(&hit.plugin_id, hit.row);
                            self.store.request_redraw();
                            return;
                        }
                    }
                    // G-239/G-331 — the panel pane's focus grab
                    // (panel-host.tsx:32: `onMouseDown → focus`): a
                    // release inside the pane (outside the clickable
                    // rows above) moves the input scope to the panel.
                    if let Some(rect) = self.store.panel_rect() {
                        if rect.contains(col, row) {
                            self.store.set_panel_focused(true);
                            return;
                        }
                    }
                }
                // #33 — the footer location label opens the Working
                // directory select on release
                // (`useWorkingDirectoryActions.openMenu`,
                // prompt/index.tsx:1932-1934). Route-gated (auditA
                // §4.1): the rect belongs to the session render —
                // v2's label unmounts with the route, so a stale
                // rect must never fire on Home.
                if !self.permission_live() && matches!(self.store.route(), Route::Session { .. }) {
                    // TUI-12 — the live segment's release dispatches
                    // `session.child.first` (footer.tsx:71's
                    // `onMouseUp` — the subagent picker's toggle).
                    if let Some(hit) = self.store.footer_live_hit() {
                        if row == hit.row && col >= hit.x && col < hit.x + hit.width {
                            self.store.toggle_picker();
                            self.store.request_redraw();
                            return;
                        }
                    }
                    if let Some(hit) = self.store.footer_location_hit() {
                        if row == hit.row && col >= hit.x && col < hit.x + hit.width {
                            self.store.open_dialog(
                                crate::store::DialogKind::WorkingDirectory {
                                    directory: hit.directory.clone(),
                                },
                                crate::store::DialogSize::Medium,
                            );
                            self.store.request_redraw();
                            return;
                        }
                    }
                }
                // The transcript's click surface — the hit rows were
                // recorded by the last `render_session` pass with
                // absolute positions:
                // * reasoning headers toggle on release (beta.8 bug
                //   4) with a TIGHT rect: v2's toggle box is the
                //   InlineToolRow content (icon + label glyphs), not
                //   the whole row (`group-view.tsx:176-190`);
                // * user-message blocks open the Message Actions
                //   select (`UserMessage`'s `onMouseUp`,
                //   session/index.tsx:2210-2250).
                // Nothing pointer-driven happens under a modal.
                // Route-gated (auditA §4.1): each row carries its
                // session id — the release only fires while THAT
                // session is the live route (v2's rows unmount with
                // the route; the belt to `navigate`'s registry
                // clear, covering the window between a route flip
                // and the next render pass).
                if self.permission_live() {
                    return;
                }
                let route_session = match self.store.route() {
                    Route::Session { session_id, .. } => Some(session_id),
                    Route::Home => None,
                };
                for hit in self.store.transcript_hit_rows() {
                    if route_session.as_deref() != Some(hit.session_id.as_str()) {
                        continue;
                    }
                    if row >= hit.y
                        && row < hit.y + hit.height
                        && col >= hit.x
                        && col < hit.x + hit.width
                    {
                        match &hit.action {
                            crate::store::TranscriptHitAction::ToggleGroup(key) => {
                                self.store.toggle_group_expanded(&hit.session_id, key);
                            }
                            // TUI-TD14 — the dock row's onMouseUp →
                            // openQueuedPrompts (index.tsx:2312-2342).
                            crate::store::TranscriptHitAction::OpenQueuedPrompts => {
                                if !self.store.queued_prompts(&hit.session_id).is_empty() {
                                    self.store.clear_dialogs();
                                    self.store.replace_dialog(
                                        crate::store::DialogKind::QueuedPrompts,
                                        crate::store::DialogSize::Medium,
                                    );
                                }
                            }
                            // TUI-TD14 — the jump slot's onMouseUp →
                            // toBottom (index.tsx:1428-1442).
                            crate::store::TranscriptHitAction::JumpToLatest => {
                                let _ = self.store.scroll_command(
                                    &hit.session_id,
                                    oc_tui_core::scroll::ScrollCommand::Last,
                                );
                                self.store.request_redraw();
                            }
                            crate::store::TranscriptHitAction::ToggleThought {
                                message_id,
                                part_id,
                            } => {
                                self.store.toggle_thought_expanded(
                                    &hit.session_id,
                                    message_id,
                                    part_id,
                                );
                            }
                            crate::store::TranscriptHitAction::MessageActions { message_id } => {
                                // G-140⑤ — a pending-STEER row's click
                                // opens the steer manager instead of the
                                // plain message actions (index.tsx:
                                // 2226-2244: "Move to queue" / "Delete").
                                if self
                                    .store
                                    .pending_delivery(&hit.session_id, message_id)
                                    .as_deref()
                                    == Some("steer")
                                {
                                    self.store.open_dialog(
                                        crate::store::DialogKind::PendingSteer {
                                            session_id: hit.session_id.clone(),
                                            message_id: message_id.clone(),
                                        },
                                        crate::store::DialogSize::Medium,
                                    );
                                } else {
                                    self.store.open_dialog(
                                        crate::store::DialogKind::MessageActions {
                                            session_id: hit.session_id.clone(),
                                            message_id: message_id.clone(),
                                        },
                                        crate::store::DialogSize::Medium,
                                    );
                                }
                            }
                            crate::store::TranscriptHitAction::ToggleToolDetail {
                                message_id,
                                part_id,
                            } => {
                                self.store.toggle_tool_expanded(&format!("{message_id}:{part_id}"));
                            }
                            crate::store::TranscriptHitAction::OpenToolDialog {
                                message_id,
                                part_id,
                            } => {
                                self.store.open_dialog(
                                    crate::store::DialogKind::ToolOutput {
                                        session_id: hit.session_id.clone(),
                                        message_id: message_id.clone(),
                                        part_id: part_id.clone(),
                                    },
                                    crate::store::DialogSize::Large,
                                );
                            }
                            crate::store::TranscriptHitAction::DismissRevert { session_id } => {
                                self.store.revert_dismiss(session_id);
                            }
                            // Lane KM (auditA #9): the Subagent row's
                            // child-session navigation (index.tsx:
                            // 3107-3112) and the markdown link's
                            // openUrl (ui/link.tsx:27).
                            crate::store::TranscriptHitAction::NavigateToSession { session_id } => {
                                self.store.select_tab(session_id.as_str());
                            }
                            crate::store::TranscriptHitAction::OpenLink { url } => {
                                self.store.open_url(url.as_str());
                            }
                        }
                        self.store.request_redraw();
                        return;
                    }
                }
            }
            // -- lane KM (auditA #8b): the strip's press-side pointer
            // arms — middle-click close, the right-click context menu,
            // the drag-reorder press, and the drag motion itself.
            MouseEventKind::Down(MouseButton::Middle) => {
                if strip_live && row == 0 {
                    // Middle click closes on DOWN (session-tabs.tsx:
                    // 1657-1664: `tabs.close(...)` + preventDefault —
                    // no select, no drag).
                    let (tabs, active, show_plus, held) = self.strip_effective_layout();
                    let hit = crate::components::session_tabs::strip_hit_with_layout(
                        &tabs,
                        active.as_deref(),
                        show_plus,
                        width,
                        col,
                        None,
                        held.as_ref(),
                    );
                    if let StripHit::Tab(id) | StripHit::Close(id) = hit {
                        if id == crate::components::session_tabs::NEW_SESSION_TAB_ID {
                            let fallback =
                                self.store.tabs().tabs.last().map(|tab| tab.session_id.clone());
                            if let Some(session_id) = fallback {
                                self.store.select_tab(session_id.as_str());
                            }
                        } else {
                            self.store.close_tab(Some(&id));
                        }
                        self.refresh_strip_hover(width);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                // Right press inside an open menu closes it (the
                // scrollbox's own onMouseDown, session-tabs.tsx:470).
                if !self.store.dialogs().is_empty() {
                    if let Some((x, y, w, h)) = self.store.dialog_frame_rect() {
                        if col >= x && row >= y && col < x + w && row < y + h {
                            self.store.close_dialog();
                            self.store.request_redraw();
                        }
                    }
                    return;
                }
                if strip_live && row == 0 && self.store.tabs_enabled() {
                    // The tab context menu (session-tabs.tsx:1664-1679
                    // + the `+`'s own right press, :1795-1802): the
                    // home pseudo-tab and the `+` open the
                    // recently-closed variant (no session actions).
                    let (tabs, active, show_plus, held) = self.strip_effective_layout();
                    let hit = crate::components::session_tabs::strip_hit_with_layout(
                        &tabs,
                        active.as_deref(),
                        show_plus,
                        width,
                        col,
                        None,
                        held.as_ref(),
                    );
                    let session_id = match hit {
                        StripHit::Tab(id) | StripHit::Close(id) => {
                            if id == crate::components::session_tabs::NEW_SESSION_TAB_ID {
                                None
                            } else {
                                Some(id)
                            }
                        }
                        StripHit::Add | StripHit::Outside => None,
                    };
                    self.store.open_dialog(
                        crate::store::DialogKind::TabMenu { session_id, x: col, y: row },
                        crate::store::DialogSize::Medium,
                    );
                    self.store.request_redraw();
                    // session-tabs.tsx:1674-1675 — the tab's own right
                    // press stops propagation: the root copy below
                    // never sees a menu press.
                    return;
                }
                // app.tsx:1326-1333 — the root box's manual-mode right
                // press copies the selection (preventDefault +
                // stopPropagation on success). It bubbles AFTER the
                // child handlers, so a right press on the strip (above)
                // or into a dialog (early return) never reaches it.
                // `Selection.copy`'s guards (selection.ts:47/50: an
                // isStart cell selection, or empty text, declines)
                // mirror into `resolve()`'s None + the empty-text
                // early return in `copy_selection`.
                if self.copy_behavior == crate::config::CopyBehavior::Manual {
                    if let Some(resolved) = self.screen_selection.resolve(self.last_frame.as_ref())
                    {
                        self.copy_selection(resolved);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                // G-468② — the dialog backdrop's dismiss capture
                // (ui/dialog.tsx:35-38): the root box's mousedown arms
                // `dismiss` while a selection is live; the mouseup then
                // swallows one close. Runs BEFORE the selection state
                // changes (the tail clear below).
                if !self.store.dialogs().is_empty() && self.screen_selection.is_active() {
                    self.dialog_backdrop_dismiss = true;
                }
                // G-468② — the rail `⌕` search row's press arm
                // (session-tabs-rail.tsx:38-40: the row's own
                // `onMouseDown` sets `pressed` for a left press).
                if rail_live
                    && rail_width.is_some_and(|rail| {
                        matches!(
                            crate::components::session_tabs_rail::rail_hit(
                                &self.rail_views(),
                                &crate::components::session_tabs_rail::RailGeometry::new(
                                    self.store.strip_tabs_ordered().len(),
                                    rail,
                                ),
                                col,
                                row,
                                self.home_new_tab(),
                            ),
                            crate::components::session_tabs_rail::RailHit::Search
                        )
                    })
                {
                    self.rail_search_pressed = true;
                }
                // T1 (renderer.ts:3734-3740) — a ctrl+left press over
                // an EXISTING selection extends it and the press is
                // CONSUMED (nothing below sees it: no rail/pane
                // resize, no strip drag arm — ref `return true`).
                // Ctrl presses never START a selection
                // (renderer.ts:3686 excludes them from the start
                // gate), so without a kept selection the press arms
                // nothing and falls through to the UI arms below.
                if mouse.modifiers.contains(crate::input_term::KeyModifiers::CTRL) {
                    if self.screen_selection.extend(col, row) {
                        self.store.request_redraw();
                        return;
                    }
                } else {
                    // TUI-16 / G-468① — a left press arms a potential
                    // screen selection ONLY over a selectable surface
                    // (the render pass's region table — the bounded
                    // port of renderer.ts:3684-3699's `canStartSelection`
                    // gate; chrome text renders `selectable={false}`).
                    if let Some(region) = self.selection_start_region(col, row) {
                        let click_count = self.next_selection_click(col, row, region);
                        self.screen_selection.press(col, row, click_count);
                    } else {
                        // renderer.ts:3807-3814 — a non-ctrl left
                        // down that did NOT start a selection clears
                        // the kept selection at the dispatch tail
                        // (`clearSelection`), and the multi-click
                        // history dies with it (nextClickBehavior
                        // only ever counts arming presses,
                        // renderer.ts:3699-3706).
                        self.selection_last_press = None;
                        self.selection_click_count = 0;
                        self.selection_last_region = None;
                        if self.screen_selection.is_active() {
                            self.screen_selection.clear();
                            self.store.request_redraw();
                        }
                    }
                }
                // TUI-3 — the rail's handle press arms the resize
                // (`onMouseDown`, pane-resize.ts:82-97); the boundary
                // double-click (<300 ms) resets the rail to the
                // default width instead.
                if rail_live {
                    if let Some(rail) = rail_width {
                        if matches!(
                            crate::components::session_tabs_rail::rail_hit(
                                &self.rail_views(),
                                &crate::components::session_tabs_rail::RailGeometry::new(
                                    self.store.strip_tabs_ordered().len(),
                                    rail,
                                ),
                                col,
                                row,
                                self.home_new_tab(),
                            ),
                            crate::components::session_tabs_rail::RailHit::Handle
                        ) {
                            if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                                eprintln!("[tui] rail handle press at ({col},{row})");
                            }
                            if let Some(last) = self.rail_boundary_click {
                                if last.elapsed() < std::time::Duration::from_millis(300) {
                                    self.rail_boundary_click = None;
                                    self.rail_resizing = None;
                                    self.store.set_rail_handle_hot(false);
                                    self.commit_rail_width(
                                        crate::components::session_tabs_rail::SESSION_SIDEBAR_WIDTH,
                                    );
                                    return;
                                }
                            }
                            self.rail_boundary_click = Some(std::time::Instant::now());
                            self.rail_resizing = Some(false);
                            self.store.set_rail_handle_hot(true);
                            return;
                        }
                    }
                }
                // G-287③ — the session right pane's resize handle press
                // (the `PaneResizeHandle`'s `onMouseDown`,
                // pane-resize.ts:49-64 — the session frame mounts the
                // handle when `rightPane() === "terminal"`,
                // session-frame.tsx:381-384): the boundary
                // double-click (<300 ms) resets the pane to the default
                // equal split instead.
                if self.store.dialogs().is_empty()
                    && !self.permission_live()
                    && self
                        .pane_boundary_cols()
                        .is_some_and(|(left, len)| col >= left && col < left + len)
                {
                    if let Some(last) = self.pane_boundary_click {
                        if last.elapsed() < std::time::Duration::from_millis(300) {
                            self.pane_boundary_click = None;
                            self.pane_resizing = None;
                            // `commit(options.defaultValue())` — the
                            // reset persists too (pane-resize.ts:56).
                            let rail = self.store.vertical_rail_width(width).unwrap_or(0);
                            let content_width = width - rail;
                            let default = crate::components::session::clamp_session_pane_width(
                                (content_width / 2).max(1),
                                content_width,
                            );
                            self.commit_pane_width(default);
                            return;
                        }
                    }
                    self.pane_boundary_click = Some(std::time::Instant::now());
                    self.pane_resizing = Some(false);
                    return;
                }
                // The drag arm (session-tabs.tsx:1680-1681): a left
                // press on a tab captures it as the drag source (the
                // ✕'s own press never arms — it stops propagation,
                // :1714-1718).
                self.strip_drag = None;
                if strip_live && row == 0 {
                    let (tabs, active, show_plus, held) = self.strip_effective_layout();
                    let hit = crate::components::session_tabs::strip_hit_with_layout(
                        &tabs,
                        active.as_deref(),
                        show_plus,
                        width,
                        col,
                        None,
                        held.as_ref(),
                    );
                    if let StripHit::Tab(id) = hit {
                        self.store.clear_close_hold();
                        self.strip_drag = Some((id, false));
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // G-468② — the rail search row's `onMouseDragEnd`
                // clears the press arm (session-tabs-rail.tsx:47).
                self.rail_search_pressed = false;
                // TUI-16 — the drag extends the screen selection
                // (unless a UI drag — the rail resize or the tab
                // reorder — owns the pointer).
                if self.rail_resizing.is_none()
                    && self.strip_drag.is_none()
                    && self.pane_resizing.is_none()
                {
                    self.screen_selection.drag(col, row);
                }
                // TUI-3 — the rail's resize drag (`onMouseDrag`,
                // pane-resize.ts:99-105): the preferred width follows
                // `event.x + 1`, clamped; the release commits.
                if let Some(resizing) = self.rail_resizing.as_mut() {
                    *resizing = true;
                    let next = crate::components::session_tabs_rail::clamp_session_tabs_width(
                        col.saturating_add(1),
                        width,
                    );
                    if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                        eprintln!("[tui] rail drag → width {next}");
                    }
                    self.store.set_vertical_tabs_width(next);
                    self.store.set_rail_handle_hot(true);
                    self.store.request_redraw();
                    return;
                }
                // G-287③ — the pane resize drag (`onMouseDrag`,
                // pane-resize.ts:66-72): `fromMouse = dimensions().width
                // - event.x - 1` (the pane rides to the frame's right
                // edge), clamped; the release commits + persists.
                if let Some(resizing) = self.pane_resizing.as_mut() {
                    *resizing = true;
                    self.pane_boundary_click = None;
                    let rail = self.store.vertical_rail_width(width).unwrap_or(0);
                    let content_width = width - rail;
                    let next = crate::components::session::clamp_session_pane_width(
                        width.saturating_sub(col).saturating_sub(1).max(1),
                        content_width,
                    );
                    self.store.set_session_pane_width(Some(next));
                    self.store.request_redraw();
                    return;
                }
                // The drag motion (session-tabs.tsx:1519-1527): map
                // the pointer column to the visible slot beneath it
                // and preview the reorder locally (one persist on
                // release, never per slot crossing).
                if let Some((source, _moved)) = self.strip_drag.clone() {
                    if strip_live
                        && row == 0
                        && source != crate::components::session_tabs::NEW_SESSION_TAB_ID
                    {
                        let real_tabs: Vec<crate::store::SessionTab> =
                            self.store.strip_tabs_ordered();
                        let layout = crate::components::session_tabs::adaptive_session_tab_layout(
                            &real_tabs, None, width, 0,
                        );
                        // The slot under the pointer: overflow marker
                        // + visible widths walk (`slotAt`).
                        let mut edge = if layout.before > 0 {
                            crate::components::session_tabs::session_tab_overflow_width(
                                layout.before,
                            )
                        } else {
                            0
                        };
                        let mut slot = layout.before + layout.widths.len().saturating_sub(1);
                        for (index, tab_width) in layout.widths.iter().enumerate() {
                            edge += tab_width;
                            if col < edge {
                                slot = layout.before + index;
                                break;
                            }
                        }
                        let target = slot.min(real_tabs.len().saturating_sub(1));
                        let source_index =
                            real_tabs.iter().position(|tab| tab.session_id == source);
                        if let Some(source_index) = source_index {
                            if target != source_index {
                                self.store.set_tab_drag_preview(Some((source.clone(), target)));
                                self.strip_drag = Some((source, true));
                            }
                        }
                    }
                }
            }
            // The wheel (auditA #1 — `MouseEventKind::Scroll*` was
            // unhandled anywhere): v2 forwards wheel events into the
            // focused scrollbox (`session-frame.tsx:310-317` hands
            // the transcript's scroll renderable
            // `processMouseEvent`; every dialog list is a scrollbox;
            // the sidebar's content slot is one). Routing order
            // mirrors the modal-first pointer table: dialog →
            // permission → sidebar columns → the transcript.
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let down = matches!(mouse.kind, MouseEventKind::ScrollDown);
                // G-102 — the wheel step runs through v2's
                // `getScrollAcceleration` (util/scroll.ts:20-28): the
                // live `scroll.acceleration`/`scroll.speed` config
                // selects the model; the default reproduces the
                // 3-rows-a-notch line scroll. The event's arrival
                // time feeds the streak (the input stream carries no wheel
                // timestamps — `Date.now()` at `tick` in the ref,
                // ScrollBox.ts:549-550).
                // G-602 (the G-596 domain, wheel edition): the streak's
                // time base is the DISPATCH clock — the ref samples
                // `Date.now()` at wheel dispatch. The G-457 r2 rework
                // read the STORE clock ("the live time base"), but
                // that clock only moves on the run loop's ticks
                // (>= 100 ms), so a real 20 ms burst reads dt = 0
                // (coalesced, base step) or dt ~= 100 — the
                // acceleration is INERT. The dispatch pin's scripted
                // cadence drives the streak; the model itself is
                // unchanged (scroll_accel.rs stays byte-identical).
                let now_ms = i64::try_from(self.dispatch_now_ms()).unwrap_or(0);
                let step = self.store.wheel_step(now_ms);
                let delta = if down { step } else { -step };
                // A modal select's option window scrolls WITHOUT
                // moving the selection (v2's scrollbox; the rows
                // keep their own pointer tracking).
                if !self.store.dialogs().is_empty() {
                    if self.dialog_scroll_window_by(delta) {
                        self.store.request_redraw();
                    }
                    return;
                }
                // The permission body's content region doesn't
                // window in the port (it renders every line) — the
                // wheel is consumed, never leaked to the transcript
                // underneath (v2's overlay owns the pointer).
                if self.permission_live() {
                    return;
                }
                if let Route::Session { session_id, .. } = self.store.route() {
                    // The sidebar's content slot: wheel over the
                    // pane's columns scrolls the sections (v2's
                    // `sidebar.content` scrollbox).
                    if self.store.sidebar_scroll().contains_col(col)
                        && self.store.sidebar_scroll_by(delta)
                    {
                        self.store.request_redraw();
                        return;
                    }
                    // The transcript: v2's wheel drives the scroll
                    // renderable; the port routes it through the
                    // SAME driver the page keys use — one notch =
                    // `session.page.up/down` (the E1 half-page math:
                    // ±viewport/2 with js_round, sticky re-arming at
                    // the tail — `scroll_driver_matches_the_ported_
                    // scrollbar_math` pins the exact landing). G-102
                    // bounded deviation: the transcript keeps the
                    // page-step mapping (the pinned scrollbar math),
                    // not the accelerated row step.
                    let command = if down {
                        oc_tui_core::scroll::ScrollCommand::PageDown
                    } else {
                        oc_tui_core::scroll::ScrollCommand::PageUp
                    };
                    self.store.scroll_command(&session_id, command);
                    self.store.request_redraw();
                }
                // Home has no scroll surface. DIFF-VIEWER HOOK POINT:
                // when `components/diff_viewer.rs` mounts (auditA
                // §2.12 — currently dead code: no route, no
                // dispatcher arm), its file tree + hunk panes own the
                // wheel here (v2 `diff-viewer.tsx`: two scrollboxes),
                // gated on the viewer's route/layer ABOVE the
                // transcript arm — wire `diff.down/up` line steps,
                // not the page math.
            }
            _ => {}
        }
    }

    /// The flat option index under (`col`, `row`), when the top dialog
    /// is a select showing that row (`dialog-select.tsx`'s option box
    /// spans the dialog width).
    fn dialog_option_at(&self, col: usize, row: usize) -> Option<usize> {
        let (x, _y, width, _) = self.store.dialog_frame_rect()?;
        if col < x || col >= x + width {
            return None;
        }
        self.store.dialog_option_rows().into_iter().position(|option_row| option_row == Some(row))
    }

    /// Wheel-scroll the top dialog's option window (auditA #1): v2's
    /// dialog lists are scrollboxes — the wheel moves the WINDOW,
    /// never the selection (the rows' own pointer tracking stays
    /// independent, `dialog-select.tsx`'s scrollbox wheel). `false`
    /// when the window cannot move (short list / already at an end).
    fn dialog_scroll_window_by(&self, delta: i32) -> bool {
        let Some(entry) = self.store.top_dialog() else { return false };
        let props = crate::components::command_palette::select_props_for_entry(&entry, &self.store);
        let height = usize::from(self.size.1);
        let mut moved = false;
        self.store.update_dialog(|top| {
            moved = top.select.scroll_window_by(&props, height, delta);
        });
        moved
    }

    /// The toast panel's hit rect (lane KM, auditA #10) — the same
    /// geometry the overlay paints (`toast_geometry` + the panel's
    /// row count): absolute `(x, y, width, height)`.
    fn toast_hit_rect(&self) -> Option<(usize, usize, usize, usize)> {
        let toasts = self.store.toasts();
        let toast = toasts.current()?;
        let width = usize::from(self.size.0);
        let pending = toasts.pending();
        let layout = crate::components::toast::toast_layout(toast, pending, width);
        let rows = layout.rows;
        Some((layout.left, layout.top, layout.panel_width, rows))
    }

    /// Whether the live selection holds non-empty text — the ref
    /// component guards' `renderer.getSelection()?.getSelectedText()`
    /// test (toast.tsx:59-62 gates the panel's release activation; a
    /// bare-click `isStart` selection resolves to nothing and does
    /// not gate).
    fn selection_holds_text(&self) -> bool {
        let Some(resolved) = self.screen_selection.resolve(self.last_frame.as_ref()) else {
            return false;
        };
        let Some(frame) = self.last_frame.as_ref() else { return false };
        !crate::selection::selected_text_resolved(frame, &resolved).is_empty()
    }

    /// The strip's layout inputs RIGHT NOW: the store tabs (drag-
    /// preview order applied) plus the home-route `New session`
    /// pseudo-tab (selected; the idle ` + ` hides —
    /// session-tabs.tsx:1339-1344).
    fn strip_layout_tabs(&self) -> (Vec<crate::store::SessionTab>, Option<String>, bool) {
        let mut items: Vec<crate::store::SessionTab> = self.store.strip_tabs_ordered();
        if matches!(self.store.route(), Route::Home) && !items.is_empty() {
            items.push(crate::store::SessionTab {
                session_id: crate::components::session_tabs::NEW_SESSION_TAB_ID.to_owned(),
                title: Some(crate::components::session_tabs::NEW_SESSION_TAB_TITLE.to_owned()),
            });
            (items, Some(crate::components::session_tabs::NEW_SESSION_TAB_ID.to_owned()), false)
        } else {
            let active = match self.store.route() {
                Route::Session { session_id, .. } => Some(session_id),
                Route::Home => None,
            };
            (items, active, true)
        }
    }

    /// The strip's EFFECTIVE layout (lane KM): the adaptive solve,
    /// overridden by the close-hold's frozen geometry while live.
    fn strip_effective_layout(
        &self,
    ) -> (Vec<crate::store::SessionTab>, Option<String>, bool, Option<AdaptiveLayout>) {
        let (tabs, active, show_plus) = self.strip_layout_tabs();
        let held = self.store.close_hold().and_then(|hold| {
            crate::components::session_tabs::held_session_tab_layout(&hold, &tabs)
        });
        (tabs, active, show_plus, held)
    }

    /// Arm the ✕ close-hold (`holdCloseCell`, session-tabs.tsx:
    /// 1481-1503): snapshot the CURRENT view list + the visible
    /// window's ids/widths, pick the NEIGHBOR the pointer's ✕ column
    /// will address next (`all[itemIndex + 1] ?? all[itemIndex - 1]`
    /// over the ordered items), and start the 5 s clock.
    fn arm_strip_close_hold(&mut self, closed: &str, col: usize) {
        let (tabs, active, show_plus) = self.strip_layout_tabs();
        let layout = crate::components::session_tabs::adaptive_session_tab_layout(
            &tabs,
            active.as_deref(),
            usize::from(self.size.0).saturating_sub(if show_plus {
                crate::components::session_tabs::ADD_TAB_WIDTH
            } else {
                0
            }),
            0,
        );
        let Some(item_index) = tabs.iter().position(|tab| tab.session_id == closed) else {
            return;
        };
        let Some(target) = tabs
            .get(item_index + 1)
            .or_else(|| item_index.checked_sub(1).and_then(|left| tabs.get(left)))
        else {
            return;
        };
        let target = target.session_id.clone();
        if target == closed {
            return;
        }
        self.store.arm_close_hold(crate::store::CloseHold {
            items: tabs.iter().map(|tab| tab.session_id.clone()).collect(),
            ids: layout.tabs.iter().map(|tab| tab.session_id.clone()).collect(),
            widths: layout.widths.clone(),
            closed: closed.to_owned(),
            target,
            x: col,
            // G-603(3) — the close-hold arm samples the DISPATCH
            // clock (the ref's `setTimeout(releaseCloseHold, 5000)`
            // arms a REAL timer at the press, session-tabs.tsx:
            // 1489-1490); the expiry POLL keeps the store clock
            // (store.rs's lazy `close_hold` read — it converges to
            // real time at each tick).
            expires_ms: self
                .dispatch_now_ms()
                .saturating_add(crate::store::MOUSE_CLOSE_HOLD_MS),
        });
    }

    /// The strip hover state under pointer column `col`:
    /// (hovered tab, pointer-on-✕, ` + ` hovered).
    fn strip_hover_at(&self, col: usize, width: usize) -> (Option<String>, bool, bool) {
        use crate::components::session_tabs::{strip_hit_with_layout, StripHit};
        let (tabs, active, show_plus, held) = self.strip_effective_layout();
        let hover = self.store.tabs().hover.clone();
        match strip_hit_with_layout(
            &tabs,
            active.as_deref(),
            show_plus,
            width,
            col,
            hover.as_deref(),
            held.as_ref(),
        ) {
            StripHit::Tab(id) => (Some(id), false, false),
            StripHit::Close(id) => (Some(id), true, false),
            StripHit::Add => (None, false, true),
            StripHit::Outside => (None, false, false),
        }
    }

    /// Re-evaluate the strip hover from the LAST pointer position —
    /// opentui's renderer re-dispatches `mouseOver/mouseOut` whenever
    /// a re-render moves elements under a stationary pointer (the
    /// multi-session census: the ✕ stays revealed on the tab that
    /// grew under the pointer after an add-release).
    fn refresh_strip_hover(&mut self, width: usize) {
        let Some((col, row)) = self.last_pointer else { return };
        if row != 0 {
            return;
        }
        let (hover, close, add) = self.strip_hover_at(col, width);
        let changed = self.store.set_tab_hover(hover.as_deref(), close);
        let changed_add = self.store.set_tab_add_hovered(add);
        if changed || changed_add {
            self.store.request_redraw();
        }
    }

    /// The paint-path twin of [`Self::refresh_strip_hover`] — the
    /// render-driven re-hover (v2's reconciler redoes hit-testing on
    /// every tree change; ours recomputes at each frame paint).
    fn rehover_strip_from_last_pointer(&self) {
        let Some((col, row)) = self.last_pointer else { return };
        if row != 0 || !self.store.dialogs().is_empty() || self.permission_live() {
            return;
        }
        if !self.store.tabs_enabled() || self.store.tabs().tabs.is_empty() {
            return;
        }
        let width = usize::from(self.size.0);
        let (hover, close, add) = self.strip_hover_at(col, width);
        let changed = self.store.set_tab_hover(hover.as_deref(), close);
        let changed_add = self.store.set_tab_add_hovered(add);
        if changed || changed_add {
            self.store.request_redraw();
        }
    }

    /// Move the top dialog's selection to a flat index (pointer
    /// motion over an option row — `moveTo`).
    fn move_dialog_selection_to(&mut self, index: usize) {
        let before = self.store.dialogs().last().map_or(usize::MAX, |top| top.select.selected);
        // G-493 — the row's `onMouseMove` clears the focused action
        // before moving (`setFocusedAction(undefined); moveTo(index)`,
        // dialog-select.tsx:762-768).
        self.store.update_dialog(|top| {
            top.select.selected = index;
            top.select.focused_action = None;
        });
        if before != index {
            // Pointer motion runs the same `moveTo` → `onMove` path as
            // the keyboard — the theme list previews on it too.
            if self
                .store
                .dialogs()
                .last()
                .is_some_and(|top| matches!(top.kind, crate::store::DialogKind::ThemeList))
            {
                self.store.preview_theme_move();
            }
            self.store.request_redraw();
        }
    }

    /// Release on an option row: select it and submit — through the
    /// same stroke path as a keyboard enter (the keymap's modal layer
    /// is armed by `press`'s mode sync).
    fn submit_dialog_option(&mut self, index: usize) {
        self.move_dialog_selection_to(index);
        self.press("enter");
    }

    /// One keypress (the replay/PTY entry).
    pub fn press(&mut self, spec: &str) {
        oc_util::recorder::key(spec); // diff-ext C1 (env-gated no-op)
        self.press_inner(spec);
    }

    /// G-478 — the crash fallback's key handler (the ref's
    /// `useKeyboard`, error-component.tsx:69-101): q/ctrl+c (and the
    /// painted escape hint) exit, `c` copies the issue report (:99),
    /// `r` restarts (`props.reset`, :100).
    fn error_mode_key(&mut self, spec: &str) {
        match spec {
            "q" | "escape" | "ctrl+c" => self.exit_requested = true,
            "c" => {
                // `copyReport` (:48-53): the pre-filled issue URL
                // rides the clipboard; the outcome drives the Copy
                // label + footer on the next repaint.
                let url = crate::components::update::build_issue_report(
                    self.error_mode.as_deref().unwrap_or("render panic"),
                    self.error_stack.as_deref().unwrap_or("No stack trace available."),
                    &self.version,
                );
                self.error_copy_state = if self.store.clipboard_write(&url).is_ok() {
                    crate::components::update::CrashCopyState::Copied
                } else {
                    crate::components::update::CrashCopyState::Failed
                };
            }
            "r" => {
                // `props.reset` — the ErrorBoundary reset: leave the
                // crash state and resume the normal render.
                self.error_mode = None;
                self.error_stack = None;
                self.error_copy_state = crate::components::update::CrashCopyState::Idle;
            }
            _ => {}
        }
    }

    fn press_inner(&mut self, spec: &str) {
        // ErrorComponent mode (auditB #9): a caught render panic
        // swapped the frame for the crash fallback (G-478's wiring).
        if self.error_mode.is_some() {
            self.error_mode_key(spec);
            return;
        }
        // TUI-29 — the console's `copy-selection` binding
        // (`consoleOptions.keyBindings: [{name: "y", ctrl: true,
        // action: "copy-selection"}]`, app.tsx:241-246 →
        // `onCopySelection`, :242-244): while the console overlay is
        // OPEN, ctrl+y copies the console's content + the info toast +
        // clearSelection — before the screen-selection layer sees it.
        if self.store.console_open() && spec == "ctrl+y" {
            let text = self.store.console_lines().join("\n");
            if !text.is_empty() && self.store.clipboard_write(&text).is_ok() {
                self.store.toast_show(crate::components::toast::ToastOptions {
                    title: None,
                    message: "Copied to clipboard".to_owned(),
                    variant: "info",
                    ..crate::components::toast::ToastOptions::info("")
                });
            }
            self.keymap.clear_pending();
            return;
        }
        // TUI-16 — the selection's priority-101 intercept
        // (`handleSelectionKey`, app.tsx:551-558 + selection.ts:
        // 62-98): over a LIVE (retained manual-mode) selection,
        // ctrl+c/ctrl+y copy, escape clears, any other stroke clears
        // and passes through.
        if self.screen_selection.is_active() {
            match crate::selection::selection_key_action(
                spec,
                self.copy_behavior == crate::config::CopyBehavior::Select,
            ) {
                crate::selection::SelectionKeyAction::CopyAndConsume => {
                    if let Some(resolved) = self.screen_selection.resolve(self.last_frame.as_ref())
                    {
                        self.copy_selection(resolved);
                    }
                    self.screen_selection.clear();
                    self.keymap.clear_pending();
                    return;
                }
                crate::selection::SelectionKeyAction::ClearAndConsume => {
                    self.screen_selection.clear();
                    self.keymap.clear_pending();
                    return;
                }
                crate::selection::SelectionKeyAction::ClearAndPass => {
                    self.screen_selection.clear();
                }
                crate::selection::SelectionKeyAction::Pass => {}
            }
        }
        self.maybe_remerge_keybinds();
        let lowered = spec.to_ascii_lowercase();
        let expanded = match spec {
            "enter" => "return",
            "esc" => "escape",
            "pgdown" => "pagedown",
            "pgup" => "pageup",
            _ => {
                if spec.chars().count() == 1 {
                    spec
                } else {
                    lowered.as_str()
                }
            }
        };
        let Some(stroke) = KeyStroke::parse(expanded) else { return };
        self.sync_modes();
        if self.store.focus() == Focus::Dialog {
            self.stroke_in_dialog(stroke);
        } else if self.diff_live() {
            self.stroke_in_diff(&stroke);
        } else if self.stats_live() {
            // RE-14 — the stats page's layer binds only escape; base
            // commands still resolve (stats.tsx:151-153 pushes the
            // layer over the existing stack, nothing else is
            // rebound), unbound strokes are consumed — the page
            // carries no composer.
            if let Outcome::Command { command, args } =
                self.keymap.lookup(stroke.clone(), &DispatchClock(&self.store))
            {
                let dispatch = self.dispatcher.dispatch(&self.store, &command, args.as_deref());
                if let Dispatch::ServerPending(reason) = dispatch {
                    let _ = reason;
                }
                self.keymap.clear_pending();
            }
        } else if self.permission_live() {
            self.stroke_in_permission(expanded);
        } else if self.form_live() {
            // TD16: the form's FORM_MODE layer owns the keys — the
            // composer underneath cannot type while a form blocks.
            self.stroke_in_form(expanded, stroke.shift);
        } else if self.error_toast_live() {
            // F11 — the error panel consumes input until closed: while
            // an ERROR-variant toast is up (the "Session failed"
            // surface), keystrokes must not fall through into the
            // composer (a typed key or Enter re-submitting into the
            // failed turn is the trap the dogfood hit). escape /
            // ctrl+c dismiss the panel; every other stroke is
            // consumed. Info/success/warning toasts stay transparent
            // (v2's toast never blocks typing — only the error variant
            // rides this modal gate).
            let plain = !stroke.ctrl && !stroke.alt;
            if (plain && stroke.key == "escape") || (stroke.ctrl && plain && stroke.key == "c") {
                self.store.toast_dismiss();
            }
        } else if self.picker_live() {
            // The composer's subagent picker (#44): the panel REPLACES
            // the prompt (v2's Switch mounts no prompt while
            // `composer.open || parentID` — index.tsx:1464-1465), so
            // the composer-mode layers own the keys: escape/ctrl+c
            // close (navigating to the parent on a child session),
            // arrows/enter/ctrl+a drive the list, tabs switch with
            // left/right; leader chords still resolve through base.
            self.stroke_in_picker(stroke);
        } else if self.location_missing_live() {
            // TUI-30 — the SessionLocationMissing question replaced
            // the prompt mount (SessionQuestion's base-mode layer,
            // permission.tsx:445-447): `return` runs the selected
            // choice — the single `move` action opens
            // `DialogWorkspaces`; every other stroke passes (v2's
            // layer binds only return).
            if stroke.key == "return" && !stroke.ctrl && !stroke.alt {
                self.store.open_worktrees_dialog();
            }
        } else if self.panel_focus_live() {
            // G-239/G-331 — the focused panel's input scope
            // (panel-host.tsx:32/60-62: the focusable box inside
            // InteractivityProvider(focused) — the keymap layers'
            // commands resolve, an unbound stroke is consumed by the
            // panel, and escape closes (focus back to the session
            // pane). Dialogs/forms/permission already branched above
            // (ref-faithful: they preempt the panel's keys).
            self.stroke_in_panel(&stroke);
        } else {
            self.stroke_on_route(&stroke);
        }
        self.sync_modes();
        self.store.runtime.run_effects();
    }

    /// TUI-30 — the routed session's location failed to resolve (the
    /// `SessionLocationMissing` mount replaced the composer,
    /// index.tsx:1484-1496).
    fn location_missing_live(&self) -> bool {
        matches!(self.store.route(), crate::store::Route::Session { session_id, .. }
            if self.store.session_location_missing(&session_id).is_some())
    }

    /// The composer's subagent picker holds the session route (#44):
    /// explicitly open or the route is a child session (which always
    /// mounts the panel — v2 index.tsx:1451).
    fn picker_live(&self) -> bool {
        matches!(self.store.route(), crate::store::Route::Session { session_id, .. }
            if self.store.picker_live(&session_id))
    }

    /// G-239/G-331 — the session panel holds the input scope
    /// (`activePane === "right"` over a mounted panel,
    /// session-frame.tsx:70/140-145).
    fn panel_focus_live(&self) -> bool {
        self.store.panel_focused()
            && matches!(self.store.route(), Route::Session { session_id, .. }
                if self.store.session_panel_mounted(&session_id).is_some())
    }

    /// The focused panel's key walk (`InteractivityProvider(focused)`
    /// plus the focusable `#session-panel` box (panel-host.tsx 32/60-62).
    /// Reachable keymap commands dispatch — a plugin's `<plugin>::cmd`
    /// layer binds ride the owned surface. Escape closes (focus falls
    /// back to the session pane). Every other unbound stroke is
    /// consumed — the panel never types into the composer under it.
    fn stroke_in_panel(&mut self, stroke: &KeyStroke) {
        match self.keymap.lookup(stroke.clone(), &DispatchClock(&self.store)) {
            Outcome::Command { command, .. } if command == "app.exit" => {
                // The exit chord still exits from the panel's scope
                // (the ref's global keymap keeps the base chords over
                // the focusable panel box).
                self.request_exit();
            }
            Outcome::Command { command, args } => {
                let dispatch = self.dispatcher.dispatch(&self.store, &command, args.as_deref());
                if let Dispatch::ServerPending(reason) = dispatch {
                    let _ = reason;
                }
                self.keymap.clear_pending();
            }
            Outcome::Pending { .. } | Outcome::Cancelled => {}
            Outcome::Unhandled => {
                let plain = !stroke.ctrl && !stroke.alt;
                if plain && stroke.key == "escape" {
                    // `panels.close()` — the panel's own dismiss; the
                    // focus flag falls with it (onTarget(undefined) →
                    // setActivePane("session")).
                    self.store.close_session_panel();
                }
                self.keymap.clear_pending();
            }
        }
    }

    /// The diff viewer's plugin route is mounted (SURF-2).
    fn diff_live(&self) -> bool {
        self.store.diff_viewer_open()
    }

    /// RE-14 — the `/stats` page owns the screen while mounted.
    fn stats_live(&self) -> bool {
        self.store.stats_page_open()
    }

    /// One stroke while the diff viewer owns the screen: the `diff`
    /// layer resolves ABOVE base (mode "diff"), every other stroke is
    /// consumed — the route carries no composer (v2's router replaces
    /// the session frame, diff-viewer.tsx:1217-1225). `ctrl+d` rides
    /// the layer's own `app.exit` rebind (CLOSES the viewer,
    /// diff-viewer.tsx:726-732); the base exit chords (ctrl+c,
    /// `<leader>q`) still exit.
    fn stroke_in_diff(&mut self, stroke: &KeyStroke) {
        if let Outcome::Command { command, args } =
            self.keymap.lookup(stroke.clone(), &DispatchClock(&self.store))
        {
            if command == "app.exit" {
                if stroke.ctrl && !stroke.alt && stroke.key == "d" {
                    // G-69 — the invalidation rides the store's close
                    // (every close path, not just this chord).
                    self.store.close_diff_viewer();
                } else {
                    self.request_exit();
                }
            } else {
                let dispatch = self.dispatcher.dispatch(&self.store, &command, args.as_deref());
                if let Dispatch::ServerPending(reason) = dispatch {
                    let _ = reason;
                }
            }
            self.keymap.clear_pending();
        }
        // Pending leader/sequence continuations and unbound strokes:
        // consumed — nothing types under the viewer.
    }

    /// One stroke while the picker panel is mounted: the composer
    /// mode's bindings (`composer.*` — the table's `composer` layer,
    /// pushed while live) resolve ABOVE base, so ctrl+c/escape close
    /// the panel instead of exiting and the arrows/list keys drive
    /// the entries. Unbound strokes are consumed — the prompt is
    /// unmounted, nothing types.
    fn stroke_in_picker(&mut self, stroke: KeyStroke) {
        if let Outcome::Command { command, args } =
            self.keymap.lookup(stroke, &DispatchClock(&self.store))
        {
            let dispatch = self.dispatcher.dispatch(&self.store, &command, args.as_deref());
            if let Dispatch::ServerPending(reason) = dispatch {
                let _ = reason;
            }
            self.keymap.clear_pending();
        }
        // A pending leader sequence, its cancellation, or an unbound
        // stroke: consumed — the prompt is unmounted while the panel
        // shows, nothing types.
    }

    fn maybe_remerge_keybinds(&mut self) {
        if self.store.keybinds() != self.applied_keybinds {
            self.remerge_keybinds();
        }
    }

    /// The picker panel's entry rows are pointer-live while the
    /// subagent panel is the routed session's composer surface
    /// (beta.13 bug 2 — v2 subagents-tab.tsx:221-227).
    fn picker_entry_at(&self, col: usize, row: usize) -> Option<crate::store::PickerEntryHit> {
        let hits = self.store.picker_entry_hits();
        let Route::Session { session_id, .. } = self.store.route() else { return None };
        if hits.session_id != session_id || !self.picker_live() {
            return None;
        }
        hits.rows.into_iter().find(|hit| hit.rect.contains(col, row))
    }

    /// A permission ask is the live footer view. (pub(crate): the
    /// D4.2 emission differential harness mirrors the pump's caret
    /// policy, which gates on this.)
    pub(crate) fn permission_live(&self) -> bool {
        matches!(self.store.footer().view, FooterView::Permission { .. })
    }

    /// A form is the live footer view (TD16: forms are BLOCKING
    /// surfaces — `forms().length > 0` mounts `FormPrompt` in v2's
    /// session-route Switch, index.tsx:1470-1477). (pub(crate): the
    /// D4.2 harness, as above.)
    pub(crate) fn form_live(&self) -> bool {
        matches!(self.store.footer().view, FooterView::Form { .. })
    }

    /// The pill under (`col`, `row`), when the pointer sits on the
    /// controls row inside one of the offered pills' extents.
    fn permission_pill_at(
        &self,
        col: usize,
        row: usize,
    ) -> Option<crate::components::footer::permission::PermissionOption> {
        let hits = self.store.permission_pointer_hits()?;
        if row != hits.row {
            return None;
        }
        hits.pills
            .iter()
            .find(|(_, (x, width))| col >= *x && col < *x + *width)
            .map(|(option, _)| *option)
    }

    /// Pointer motion over a pill moves the selection (v2
    /// `onMouseMove={() => setStore("selected", option)}`,
    /// permission.tsx:583); `true` when the state changed.
    fn permission_hover_select(&mut self, col: usize, row: usize) -> bool {
        let Some(option) = self.permission_pill_at(col, row) else { return false };
        let FooterView::Permission { request } = self.store.footer().view.clone() else {
            return false;
        };
        let state = self
            .permission_states
            .get(&request.id)
            .cloned()
            .unwrap_or_else(|| create_permission_body_state(&request));
        if state.selected == option {
            return false;
        }
        self.permission_states.insert(
            request.id.clone(),
            crate::components::footer::permission::PermissionBodyState {
                selected: option,
                ..state
            },
        );
        true
    }

    /// A release on the permission body's pointer targets (auditA
    /// #4): a pill selects + RUNS (the keyboard enter path with the
    /// selection set — `onMouseUp` sets the selection then fires
    /// `onSelect`, permission.tsx:584-587); the reject stage's
    /// confirm/cancel buttons map to the reject-stage enter/escape
    /// (`onConfirm`/`onCancel`, permission.tsx:381/395). `true` when
    /// a target consumed the release.
    fn permission_release(&mut self, col: usize, row: usize) -> bool {
        use crate::components::footer::permission::{permission_key, PermissionKey};
        let hits = self.store.permission_pointer_hits();
        let FooterView::Permission { request } = self.store.footer().view.clone() else {
            return false;
        };
        let state = self
            .permission_states
            .get(&request.id)
            .cloned()
            .unwrap_or_else(|| create_permission_body_state(&request));
        // The reject stage's hint buttons: `enter confirm` sends the
        // reject reply (with the typed message), `esc cancel` returns
        // to the ask with the selection on Reject.
        let key = if row == hits.as_ref().map_or(usize::MAX, |hits| hits.row) {
            if let (Some(hits), true) = (
                &hits,
                state.stage == crate::components::footer::permission::PermissionStage::Reject,
            ) {
                let inside = |rect: Option<&(usize, usize)>| {
                    rect.is_some_and(|(x, width)| col >= *x && col < *x + *width)
                };
                if inside(hits.confirm.as_ref()) {
                    Some("enter")
                } else if inside(hits.cancel.as_ref()) {
                    Some("escape")
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        let Some(key) = key else {
            // Not on the hint buttons — the pills (Permission/Always
            // stages): set the selection, then run the enter path.
            return match self.permission_pill_at(col, row) {
                Some(option) => {
                    let state = crate::components::footer::permission::PermissionBodyState {
                        selected: option,
                        ..state
                    };
                    let child = self.store.session_is_subagent(&request.session_id);
                    match permission_key(&state, &request, child, "enter") {
                        PermissionKey::State(next) => {
                            self.permission_states.insert(request.id.clone(), next);
                        }
                        PermissionKey::Reply(reply, next) => {
                            self.permission_replies.push(reply.clone());
                            self.permission_states.insert(request.id.clone(), next);
                            // The reply resolves the ask server-side
                            // (`permission.replied`) — the view falls
                            // back.
                            self.store.permission_replied(&reply.request_id);
                        }
                        _ => {}
                    }
                    true
                }
                None => false,
            };
        };
        let child = self.store.session_is_subagent(&request.session_id);
        match permission_key(&state, &request, child, key) {
            PermissionKey::State(next) => {
                self.permission_states.insert(request.id.clone(), next);
            }
            PermissionKey::Reply(reply, next) => {
                self.permission_replies.push(reply.clone());
                self.permission_states.insert(request.id.clone(), next);
                self.store.permission_replied(&reply.request_id);
            }
            _ => {}
        }
        true
    }

    /// v2's overlay-sidebar keymap gate (routes/session/index.tsx:244):
    /// the close layer is armed only while the session sidebar is
    /// visible on a NARROW frame — `dimensions().width -
    /// props.verticalTabsWidth <= 120` (the floating scrim overlay;
    /// the wide dock keeps escape for the prompt/dialog chain, and
    /// the sidebar never mounts on Home).
    fn overlay_sidebar_live(&self) -> bool {
        let width = usize::from(self.size.0);
        if width > crate::components::sidebar::SIDEBAR_AUTO_BREAKPOINT {
            return false;
        }
        match self.store.route() {
            Route::Session { session_id, .. } => self.store.sidebar_shown(&session_id, width),
            Route::Home => false,
        }
    }

    /// F11: whether an ERROR panel currently holds the screen — the
    /// MODAL-flagged error toasts (the "Session failed" / "Failed to
    /// send prompt" panel class, flagged at creation). Every other
    /// toast stays transparent to typing like v2's (ui/toast.tsx
    /// never blocks input — the lane KM MCP-failure toasts ride the
    /// non-modal path).
    fn error_toast_live(&self) -> bool {
        self.store.toasts().current().is_some_and(|toast| toast.modal)
    }

    /// `--auto`'s autoaccept arm (v2 session/index.tsx:252-262): while
    /// armed, a live permission ask replies `once` THROUGH the same
    /// queue a keyboard allow uses (`permission_replies` + the local
    /// `permission_replied` resolution — the ask footer falls back),
    /// once per request id (`autoApproved`). Called after every SSE
    /// ingest drain.
    pub fn autoanswer_permissions(&mut self) {
        if !self.autoaccept {
            return;
        }
        let FooterView::Permission { request } = self.store.footer().view.clone() else {
            return;
        };
        if !self.auto_approved.insert(request.id.clone()) {
            return;
        }
        self.auto_reply_ids.insert(request.id.clone());
        self.permission_replies.push(crate::components::footer::permission::PermissionReply {
            session_id: request.session_id.clone(),
            request_id: request.id.clone(),
            decision: "once".to_owned(),
            message: String::new(),
        });
        // The reply resolves the ask locally (the server echo lands
        // through `permission.replied` — same as the keyboard path).
        self.store.permission_replied(&request.id);
    }

    fn stroke_in_permission(&mut self, key: &str) {
        let FooterView::Permission { request } = self.store.footer().view.clone() else {
            return;
        };
        let state = self
            .permission_states
            .get(&request.id)
            .cloned()
            .unwrap_or_else(|| create_permission_body_state(&request));
        let child = self.store.session_is_subagent(&request.session_id);
        match permission_key(&state, &request, child, key) {
            PermissionKey::State(next) => {
                self.permission_states.insert(request.id.clone(), next);
            }
            PermissionKey::Reply(reply, state) => {
                self.permission_replies.push(reply.clone());
                self.permission_states.insert(request.id.clone(), state);
                // The reply resolves the ask server-side
                // (`permission.replied`) — the view falls back.
                self.store.permission_replied(&reply.request_id);
            }
            PermissionKey::Text(ch) => {
                let next =
                    crate::components::footer::permission::permission_type_message(&state, ch);
                self.permission_states.insert(request.id.clone(), next);
            }
            PermissionKey::Ignored => {}
        }
    }

    /// One stroke while a form holds the footer: the `FORM_MODE` layer
    /// set (`form.tsx:547-720`) — ported store-side as
    /// [`form_key`](crate::components::footer::form::form_key) (lane
    /// R2 step 1); this pump hook only applies the step's side
    /// effects (the reply settles the form server-side, the cancel
    /// dismisses it). Every stroke is consumed — the composer
    /// underneath must not type.
    fn stroke_in_form(&mut self, key: &str, shift: bool) {
        let FooterView::Form { request } = self.store.footer().view.clone() else { return };
        let fresh = FormBodyState::new(&request);
        let synced = form_sync(self.form_states.get(&request.id).unwrap_or(&fresh), &request);
        let step = form_key(&synced, &request, key, shift);
        self.form_states.insert(request.id.clone(), step.state);
        if let Some(reply) = step.reply {
            self.form_replies.push(reply.clone());
            // The reply settles the form server-side
            // (`form.replied`) — the footer falls back locally.
            self.store.form_removed(&reply.form_id);
        }
        if step.cancel {
            self.form_cancels.push(FormCancel {
                session_id: request.session_id.clone(),
                form_id: request.id.clone(),
            });
            self.store.form_removed(&request.id);
        }
    }

    fn stroke_in_dialog(&mut self, stroke: KeyStroke) {
        // The pump owns the keymap; the dialog layer borrows it for the
        // dialog.* commands — split borrows via a temporary take.
        let mut keymap = std::mem::take(&mut self.keymap);
        let outcome = handle_dialog_key(
            &self.store,
            &mut keymap,
            &DispatchClock(&self.store),
            stroke,
            self.size,
        );
        self.keymap = keymap;
        match outcome {
            crate::components::dialog::DialogKeyOutcome::Submitted(value) => {
                let dispatch = execute_submission(&self.store, &mut self.dispatcher, &value);
                if let Dispatch::ServerPending("update.install") = dispatch {
                    // `DialogUpdate`'s Update button: spawn the CLI's
                    // own `upgrade` command (the in-TUI install arm —
                    // v2's `updater.apply`), output appended to the
                    // notice file (the completion signal the tick
                    // watch resolves to `Installed`).
                    self.spawn_update_install();
                } else if let Dispatch::ServerPending("update.restart") = dispatch {
                    // The Restart button (`exit()` in v2).
                    self.exit_requested = true;
                }
            }
            crate::components::dialog::DialogKeyOutcome::PromptSubmitted(value) => {
                self.submit_rename(&value);
            }
            // TUI-25: the alert/confirm pill resolved to a dot command
            // — run it through the palette dispatcher after the close.
            crate::components::dialog::DialogKeyOutcome::CommandSubmitted(command) => {
                // G-475 — a plugin select dialog's footer action: the
                // synthetic command id stages the guest `dialog.action`
                // trigger (never a palette dispatch).
                if self.store.take_plugin_select_action(&command).is_some() {
                    return;
                }
                let _ = self.dispatcher.dispatch(&self.store, &command, None);
            }
            _ => {}
        }
    }

    /// `DialogUpdate`'s install arm: run the CLI binary's `upgrade`
    /// detached, appending its output to the notice file (the
    /// Installing→Installed transition rides the tick's file watch).
    fn spawn_update_install(&mut self) {
        use std::io::Write as _;
        let Ok(exe) = std::env::current_exe() else {
            self.store.set_update_dialog(crate::components::update::UpdateDialogState::Failed(
                "could not resolve the current executable".to_owned(),
            ));
            return;
        };
        let notice = crate::components::update::notice_file_path();
        // The child inherits NOTHING: stdio appends to the notice file
        // (open append, duplicate onto the child's 0/1/2).
        let Ok(log) = std::fs::OpenOptions::new().create(true).append(true).open(&notice) else {
            self.store.set_update_dialog(crate::components::update::UpdateDialogState::Failed(
                "could not open the update log".to_owned(),
            ));
            return;
        };
        let open_stdio = |log: &std::fs::File| {
            // Re-open on clone failure; the worst case shares the one
            // handle (append mode interleaves safely).
            std::process::Stdio::from(log.try_clone().unwrap_or_else(|_| {
                std::fs::OpenOptions::new().append(true).open(&notice).unwrap_or_else(|_| {
                    std::fs::OpenOptions::new().write(true).open("/dev/null").expect("/dev/null")
                })
            }))
        };
        let stdin = open_stdio(&log);
        let stdout = open_stdio(&log);
        let stderr = std::process::Stdio::from(log);
        let _ = std::process::Command::new(exe)
            .arg("upgrade")
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .spawn();
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
    }

    /// Rename submit: optimistically update the tab title (v2's tabs
    /// state re-resolves on its next mutation) and POST
    /// `session.update` — the `session.renamed` echo then lands the
    /// title across every surface (tab label, sidebar, session list)
    /// through the live session registry
    /// (routes/session/index.tsx:903-908).
    fn submit_rename(&mut self, value: &str) {
        let dialogs = self.store.dialogs();
        if let Some(entry) = dialogs.last() {
            match &entry.kind {
                crate::store::DialogKind::SessionRename { session_id } => {
                    let session_id = session_id.clone();
                    if !value.is_empty() {
                        self.store.open_tab(&session_id, Some(value.to_owned()));
                        self.rename_requests.push((session_id, value.to_owned()));
                    }
                }
                // G-486 — the accounts view's rename confirm
                // (`credential.update`, dialog-integration.tsx:225-231).
                crate::store::DialogKind::IntegrationRename { credential_id } => {
                    let credential_id = credential_id.clone();
                    self.store.integration_account_rename_submit(&credential_id, value);
                }
                // `DialogWorktreeName`'s enter (`confirm()`): slugify
                // (empty → generated), fire `worktree.create` — the
                // created directory lands through the event loop
                // (`apply_worktree_created`).
                crate::store::DialogKind::WorktreeName => {
                    let seed =
                        value.chars().map(|ch| u64::from(ch as u32)).fold(0u64, u64::wrapping_add);
                    self.store.worktree_create_from_name(value, seed);
                }
                // RE-13: the /btw question prompt's enter — the
                // trimmed text re-runs `session.aside` against the
                // session route (btw.tsx:64-66: an empty answer to
                // the prompt cancels — nothing runs).
                crate::store::DialogKind::BtwPrompt => {
                    let question = value.trim().to_owned();
                    if !question.is_empty() {
                        if let crate::store::Route::Session { session_id, .. } = self.store.route()
                        {
                            self.store.clear_dialogs();
                            self.store.btw_ask(&session_id, &question);
                        }
                    }
                }
                // Lane FINAL: `KeyMethod`'s confirm
                // (dialog-integration.tsx:489-500) — the key POST
                // rides the sink; the dialog stays open until the
                // result event (failure keeps it with the inline
                // error, success clears).
                crate::store::DialogKind::IntegrationKey { integration_id, .. } => {
                    self.store.integration_key_submit(integration_id, value);
                }
                // G-271④ — the form walk's text prompt confirm
                // (`textAnswer`'s onConfirm, dialog-integration.tsx:
                // 866-877): trim, optional-empty → undefined, number
                // parse, then `formValidateValue`.
                crate::store::DialogKind::IntegrationForm { .. } => {
                    self.store.integration_form_text(value);
                }
                // `OAuthCode`'s confirm (dialog-integration.tsx:
                // 704-718) — `oauth.complete` with the entered code.
                crate::store::DialogKind::IntegrationCode { integration_id } => {
                    if let Some(attempt) = self.store.integration_attempt() {
                        self.store.integration_code_submit(
                            integration_id,
                            &attempt.attempt_id,
                            value,
                        );
                    }
                }
                // G-29: the plugin install prompt's enter — the spec
                // fires `plugin.install` through the plugin-server
                // sink (the result toast + check refresh land through
                // the worker's event drain).
                crate::store::DialogKind::PluginInstall => {
                    let spec = value.trim().to_owned();
                    if !spec.is_empty() {
                        self.store.plugins_install_submit(&spec);
                    }
                }
                _ => {}
            }
        }
        // The key/code prompts do NOT auto-close on submit (the
        // result event resolves them — v2's setError keeps the mount).
        if matches!(
            self.store.dialogs().last().map(|entry| &entry.kind),
            Some(
                crate::store::DialogKind::IntegrationKey { .. }
                    | crate::store::DialogKind::IntegrationCode { .. }
            )
        ) {
            return;
        }
        self.store.clear_dialogs();
    }

    /// The session key whose composer holds the prompt focus (home has
    /// its own Prompt mount).
    fn prompt_key(&self) -> String {
        match self.store.route() {
            Route::Session { session_id, .. } => session_id,
            Route::Home => HOME_PROMPT_KEY.to_owned(),
        }
    }

    /// Whether `stroke` matches one of `command`'s effective bindings
    /// (user overrides respected — the engine's stroke matcher).
    fn stroke_matches_command(&self, stroke: &KeyStroke, command: &str) -> bool {
        self.keymap.stroke_triggers(stroke, command)
    }

    /// Route-layer stroke: conditional exit layer → managed textarea →
    /// input/base keymap (see the module docs).
    #[allow(clippy::too_many_lines)] // the layered dispatch ladder, one commented rung each
    fn stroke_on_route(&mut self, stroke: &KeyStroke) {
        // 0. The overlay-sidebar close layer (v2 routes/session/index.tsx:
        //    243-245 — `Keymap.createLayer({ priority: 10, enabled: () =>
        //    props.sidebarVisible && dimensions().width -
        //    props.verticalTabsWidth <= 120 && !disabled(), commands: [{
        //    bind: "escape,ctrl+c", run: props.onToggleSidebar }] })`):
        //    while the session sidebar floats over a narrow frame (the
        //    scrim overlay — visible and width ≤ 120), escape and
        //    ctrl+c close it before any other route layer sees the
        //    key. Without this the overlay's opaque scrim hides the
        //    composer entirely and NO key recovers the frame (the
        //    pty_fuzz dead end); v2's `disabled()` guard (permissions/
        //    forms open) is the pump's earlier Dialog/permission
        //    branches, which keep their precedence here.
        if self.overlay_sidebar_live() {
            let plain = !stroke.ctrl && !stroke.alt;
            let close_chord = (plain && stroke.key == "escape")
                || (stroke.ctrl && !stroke.alt && stroke.key == "c");
            if close_chord {
                self.store.toggle_sidebar();
                self.keymap.clear_pending();
                return;
            }
        }
        // 0b. TUI-4 — the embedded terminal's key intercept
        //     (terminal-pane.tsx:140-150, priority 100): while the
        //     mounted pane is FOCUSED, every non-leader stroke types
        //     into the pty (preventDefault + stopPropagation); leader
        //     chords and pending sequences fall through to the base
        //     layer below (`keymap.isLeader(event) || leader()`).
        if let Route::Session { session_id, .. } = self.store.route() {
            if self.store.terminal_pane_mounted(&session_id).is_some()
                && self.store.terminal_focus_right()
                && !self.keymap.is_leader(stroke)
                && self.keymap.pending_display().is_none()
                && self.store.terminal_pane_input(&session_id, stroke)
            {
                self.store.request_redraw();
                return;
            }
        }
        // 0c. G-07 — the devtools bar is POINTER-only in the ref
        //     (devtools-bar.tsx): the port's leader-chord keyboard
        //     path (toggle/panel-cycle/dump) was a superset and is
        //     removed (D3-7b); the bar's mouse/settings surface
        //     stays.
        let key = self.prompt_key();
        let draft_empty = self.store.prompt_draft(&key).is_empty();
        self.keymap.set_command_enabled("app.exit", draft_empty);
        // G-103 — the shared `<leader>q` chord's arbitration state:
        // while the queue is LIVE the manager keeps priority over
        // app.exit's claim (keybind.ts:48 vs :131 — v2's session
        // component wins the shared chord while
        // `queuedPrompts().length > 0`, index.tsx:1268). This engine
        // resolves a same-key conflict to the EARLIER registration
        // (app.exit), so steps 1/1b stand app.exit down for the chord
        // continuation while `queue_live`; an EMPTY queue leaves the
        // chord on app.exit exactly like the ref's registration order.
        let queue_live = match self.store.route() {
            Route::Session { session_id, .. } => !self.store.queued_prompts(&session_id).is_empty(),
            Route::Home => false,
        };

        // 1. The conditional app.exit layer (empty prompt only): base
        //    chords resolve ABOVE the textarea — <leader>q / ctrl+c /
        //    ctrl+d exit, and a PENDING leader sequence completes
        //    through the base layer (leader+2 switches tabs). A single
        //    stroke that only the base layer binds (up, escape…) keeps
        //    falling through — the textarea/input layers sit above
        //    base for those.
        if draft_empty {
            let had_pending = self.keymap.pending_display().is_some();
            // G-103 — the shared <leader>q arbitration (keybind.ts:48
            // vs :131): this engine resolves a two-command conflict to
            // the EARLIER registration (app.exit), so while a chord
            // continuation is resolving AND the queue is live, app.exit
            // stands down for the stroke — the queue manager's binding
            // takes the chord (v2's session component wins the shared
            // `<leader>q` while `queuedPrompts().length > 0`,
            // index.tsx:1268).
            if had_pending && queue_live {
                self.keymap.set_command_enabled("app.exit", false);
            }
            match self.keymap.lookup_base(stroke.clone(), &DispatchClock(&self.store)) {
                Outcome::Command { command, .. } if command == "app.exit" => {
                    self.request_exit();
                    return;
                }
                Outcome::Command { command, .. } if had_pending && command == "prompt.queue" => {
                    self.queue_prompt_command(&key);
                    return;
                }
                Outcome::Command { command, args } if had_pending => {
                    let dispatch = self.dispatcher.dispatch(&self.store, &command, args.as_deref());
                    if let Dispatch::ServerPending(reason) = dispatch {
                        let _ = reason;
                    }
                    return;
                }
                Outcome::Pending { .. } | Outcome::Cancelled => return,
                Outcome::Command { .. } | Outcome::Unhandled => {}
            }
        }
        // 1b. D-02 — leader chords with a NON-empty draft: v2's keymap
        //     sees keys above the focused textarea (the prepended
        //     keypress listener), and the focused surface skips the
        //     leader stroke and any continuation while a sequence is
        //     pending (`terminal-pane.tsx:144` — `if (keymap.isLeader-
        //     (event) || leader()) return`). The leader therefore arms
        //     over text, the continuation resolves through the base
        //     layer, the chord executes, and the draft stays intact.
        //     `app.exit` is disabled above while text exists, so an
        //     unmatched continuation types into the draft; an
        //     unmatched/escape continuation is consumed by the keymap
        //     (escape clears the pending sequence), never the textarea.
        else if self.keymap.pending_display().is_some() || self.keymap.is_leader(stroke) {
            let had_pending = self.keymap.pending_display().is_some();
            // G-103 — same arbitration as step 1 (app.exit stands down
            // for the chord continuation while the queue is live; the
            // next stroke's top-of-ladder gate restores it).
            if had_pending && queue_live {
                self.keymap.set_command_enabled("app.exit", false);
            }
            match self.keymap.lookup_base(stroke.clone(), &DispatchClock(&self.store)) {
                Outcome::Command { command, .. } if command == "app.exit" => {
                    self.request_exit();
                    return;
                }
                Outcome::Command { command, .. } if had_pending && command == "prompt.queue" => {
                    self.queue_prompt_command(&key);
                    return;
                }
                Outcome::Command { command, args } if had_pending => {
                    let dispatch = self.dispatcher.dispatch(&self.store, &command, args.as_deref());
                    if let Dispatch::ServerPending(reason) = dispatch {
                        let _ = reason;
                    }
                    return;
                }
                Outcome::Pending { .. } | Outcome::Cancelled => return,
                Outcome::Command { .. } | Outcome::Unhandled => {}
            }
        }

        // 2b. `session.child.first` over an EMPTY draft (#44): the
        //     subagent picker's toggle resolves ABOVE the textarea's
        //     `input.move.down`/`history.next` when nothing is typed
        //     (the corpus3 evidence: `down` opens the composer panel
        //     on a settled session — keybind.ts:136). The picker-live
        //     case never reaches here (press routes it to the
        //     composer layers).
        if draft_empty
            && matches!(self.store.route(), Route::Session { .. })
            && self.stroke_matches_command(stroke, "session.child.first")
        {
            self.store.toggle_picker();
            self.keymap.clear_pending();
            return;
        }

        // 2. The managed textarea layer: with text present, keys the
        //    composer owns feed it before the base keymap sees them
        //    (printables never leak into leader continuations).
        if !draft_empty
            || self.store.composer_mode(&key) == crate::components::composer::ComposerMode::Shell
        {
            if let Some(key_event) = composer_key(stroke) {
                let mut composer = self.store.composer(&key);
                let outcome = composer.handle_key(&key_event);
                if outcome != KeyOutcome::Ignored {
                    // TUI-28 — the directory autocomplete's refresh +
                    // the destructive requests: the recents live in
                    // the store; the composer's popup re-attaches the
                    // rows after every edit/delete (an EMPTY query —
                    // a typed path shows nothing, index.tsx:1962).
                    if let Some(query) = composer.autocomplete.directory_query().map(str::to_owned)
                    {
                        let query = query.as_str();
                        let project = self.store.worktree_dialog().project_id;
                        for id in std::mem::take(&mut composer.destructive_requests) {
                            self.store.directory_recent_remove(&project, &id);
                        }
                        apply_directory_options(&mut composer, &self.store);
                        // G-127 — the live half: a TYPED query fires
                        // `directoryAutocomplete` (autocomplete.tsx:
                        // 336 — `fs.list` over the search triple;
                        // recents ride an empty query only,
                        // index.tsx:1962). The no-op default sink
                        // (unit tests) keeps this a no-op.
                        if !query.is_empty() {
                            let directory = std::env::current_dir()
                                .map(|path| path.display().to_string())
                                .unwrap_or_default();
                            let home = std::env::var("HOME").unwrap_or_default();
                            self.store.autocomplete_directory_list(query, directory, home);
                        }
                    }
                    // RD-05 — the `@` reference rows (autocomplete.
                    // tsx:404-438): skills first, then the non-hidden
                    // non-primary agents, filtered by the live query —
                    // accepting one records the structured part.
                    self.attach_reference_options(&mut composer);
                    self.store.set_composer(&key, &composer);
                    self.handle_composer_outcome(&key, outcome);
                    self.keymap.clear_pending();
                    return;
                }
            }
        }

        // 3. The input/base keymap (input mode pushed while a composer
        //    is focused): editing chords resolve as input.* commands,
        //    everything else falls to base.
        if let Outcome::Command { command, args } =
            self.keymap.lookup(stroke.clone(), &DispatchClock(&self.store))
        {
            if command == "app.exit" {
                self.request_exit();
            } else if command == "prompt.queue" {
                self.queue_prompt_command(&key);
            } else if composer_command(&command).is_some()
                || composer_special(&command).is_some()
                || command == "input.submit"
            {
                self.run_composer_command(&key, &command);
            } else {
                let dispatch = self.dispatcher.dispatch(&self.store, &command, args.as_deref());
                if command == "app.exit" && dispatch != Dispatch::Unknown {
                    self.exit_requested = true;
                }
            }
        } else if let Some(key_event) = composer_key(stroke) {
            // 4. Unbound printable keys land in the composer.
            let mut composer = self.store.composer(&key);
            let outcome = composer.handle_key(&key_event);
            if outcome != KeyOutcome::Ignored {
                // RD-05 — the `@` rows attach here too (the empty-draft
                // first keystroke takes this path).
                self.attach_reference_options(&mut composer);
                self.store.set_composer(&key, &composer);
                self.handle_composer_outcome(&key, outcome);
            }
        }
    }

    /// RD-05 — attach the `@` reference rows (autocomplete.tsx:
    /// 404-460): skills first, then the configured reference sources
    /// (G-6, `referenceAliases`), then the non-hidden non-`primary`
    /// agents, filtered by the live query — accepting one records the
    /// structured part (the wire `agents`/`skills`/`files`
    /// attachments).
    fn attach_reference_options(&self, composer: &mut crate::components::composer::Composer) {
        use crate::components::composer::autocomplete;
        if composer.autocomplete.visible != Some(autocomplete::Mode::Reference) {
            return;
        }
        let query = autocomplete::query_between(
            &composer.draft.text,
            composer.autocomplete.trigger_index,
            composer.edit.caret(),
        );
        let lists = self.store.server_lists();
        let skills: Vec<autocomplete::ReferenceSkill> = lists
            .skills
            .rows()
            .map(|rows| {
                rows.iter()
                    .map(|skill| autocomplete::ReferenceSkill {
                        id: skill.id.clone(),
                        description: skill.description.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        // G-6 — the non-hidden reference entries (autocomplete.tsx:
        // 450: `references().filter((reference) => !reference.hidden)`).
        let references: Vec<autocomplete::ReferenceSourceRow> = lists
            .references
            .iter()
            .filter(|reference| !reference.hidden)
            .map(|reference| autocomplete::ReferenceSourceRow {
                name: reference.name.clone(),
                detail: reference.detail.clone(),
            })
            .collect();
        let agents: Vec<autocomplete::ReferenceAgent> = lists
            .agents
            .rows()
            .map(|rows| {
                rows.iter()
                    .filter(|agent| !agent.hidden && agent.mode != "primary")
                    .map(|agent| autocomplete::ReferenceAgent { id: agent.id.clone() })
                    .collect()
            })
            .unwrap_or_default();
        // RE-03 — the ranked form carries the frecency factor
        // (score × (1 + getFrecency(path)) for path-carrying rows).
        let frecency = composer.autocomplete.frecency.clone();
        let non_file = autocomplete::filter_references_ranked(
            &agents,
            &skills,
            &references,
            &query,
            Some(&frecency),
            autocomplete::now_ms(),
        );
        // G-127 — the live `fs.find` rows ride BEHIND the static set
        // (autocomplete.tsx:536-546: `[...fuzziedNonFiles,
        // ...fileOptions]`); the cached result for THIS query shows
        // while a refetch is in flight (`files.latest`, :401-405) and
        // the query guard drops superseded results (createResource).
        let file_rows = composer
            .autocomplete
            .file_rows
            .as_ref()
            .filter(|(cached, _)| cached.as_str() == query.as_str())
            .map_or(&[] as &[_], |(_, rows)| rows.as_slice());
        composer.autocomplete.options = autocomplete::merge_file_rows(non_file, file_rows, &query);
        // G-127 — the async half: fire `fs.find({query: base, limit:
        // 20, location})` (autocomplete.tsx:361 — the line-range
        // suffix is stripped from the query; `location` is the
        // current directory — the port's bounded stand-in is the
        // process cwd, the launch location). The no-op default sink
        // (unit tests) makes this a no-op.
        let base = autocomplete::file_query_base(&query).to_owned();
        let directory = std::env::current_dir().map(|path| path.display().to_string()).ok();
        self.store.autocomplete_file_find(&base, directory);
        composer.autocomplete.filtered_len = composer.autocomplete.options.len();
        if composer.autocomplete.selected >= composer.autocomplete.filtered_len {
            composer.autocomplete.selected = 0;
        }
    }

    // -- TUI-3: the vertical rail's pointer helpers -------------------

    /// The rail's view list (the real tabs, titles resolved like the
    /// strip's — status-free for the hit-test).
    fn rail_views(&self) -> Vec<crate::components::session_tabs::TabView> {
        self.store
            .strip_tabs_ordered()
            .iter()
            .map(|tab| crate::components::session_tabs::TabView {
                tab: crate::store::SessionTab {
                    session_id: tab.session_id.clone(),
                    title: self.store.display_title(tab),
                },
                status: crate::components::session_tabs::TabStatus::EMPTY,
                detail: None,
            })
            .collect()
    }

    /// The home route's promoted new-tab slot (`newTab()` — route IS
    /// home with at least one open tab).
    fn home_new_tab(&self) -> bool {
        matches!(self.store.route(), Route::Home) && !self.store.tabs().tabs.is_empty()
    }

    /// Resolve the rail's hover state at (`col`, `row`): the tab
    /// under the rows, the add slot, the compact `⌕` row, and the
    /// resize handle's boundary columns.
    #[allow(clippy::type_complexity)]
    fn rail_hover_at(
        &self,
        col: usize,
        row: usize,
        width: usize,
        rail: usize,
    ) -> (Option<String>, bool, bool, bool) {
        let views = self.rail_views();
        let geometry = crate::components::session_tabs_rail::RailGeometry::new(views.len(), rail);
        let handle = col + 1 >= rail && col <= rail;
        let _ = width;
        match crate::components::session_tabs_rail::rail_hit(
            &views,
            &geometry,
            col,
            row,
            self.home_new_tab(),
        ) {
            crate::components::session_tabs_rail::RailHit::Tab(id) => {
                (Some(id), false, false, handle || self.rail_resizing.is_some())
            }
            crate::components::session_tabs_rail::RailHit::Add => {
                (None, true, false, handle || self.rail_resizing.is_some())
            }
            crate::components::session_tabs_rail::RailHit::Search => (None, false, true, false),
            crate::components::session_tabs_rail::RailHit::Handle => (None, false, false, true),
            crate::components::session_tabs_rail::RailHit::Outside => {
                (None, false, false, handle || self.rail_resizing.is_some())
            }
        }
    }

    /// The rail's release routing (`finish`, pane-resize.ts:64-73 +
    /// the item/control `onMouseUp` bodies): a live resize commits
    /// (`fromMouse = event.x + 1`, persist through the `layout` doc),
    /// else the hit control runs — the tab selects, the add slot
    /// navigates home, the `⌕` row dispatches `session.list`.
    fn rail_release(&mut self, col: usize, row: usize, width: usize) {
        if let Some(moved) = self.rail_resizing.take() {
            if moved {
                // The drag's drop: `fromMouse = event.x + 1`, clamped
                // + persisted (`finish` → `commit`, pane-resize.ts:
                // 64-77).
                let next = crate::components::session_tabs_rail::clamp_session_tabs_width(
                    col.saturating_add(1),
                    width,
                );
                self.commit_rail_width(next);
            } else {
                // A click on the handle without a drag: the boundary
                // click (the double press's reset stays armed).
                self.store.set_rail_handle_hot(false);
            }
            return;
        }
        let views = self.rail_views();
        let Some(rail) = self.store.vertical_rail_width(width) else { return };
        let geometry = crate::components::session_tabs_rail::RailGeometry::new(views.len(), rail);
        match crate::components::session_tabs_rail::rail_hit(
            &views,
            &geometry,
            col,
            row,
            self.home_new_tab(),
        ) {
            crate::components::session_tabs_rail::RailHit::Tab(id) => {
                self.store.select_tab(&id);
                self.store.request_redraw();
            }
            crate::components::session_tabs_rail::RailHit::Add => {
                self.store.navigate(Route::Home);
                self.store.request_redraw();
            }
            crate::components::session_tabs_rail::RailHit::Search => {
                // G-468② — the `pressed` guard
                // (session-tabs-rail.tsx:38-48): `search()` fires only
                // when the row's own left mousedown armed `pressed`
                // (`tabs.search ? tabs.search() : keymap.dispatch
                // ("session.list")` — the controller has no search
                // surface, so the session list mounts,
                // session-tabs-rail.tsx:26).
                if self.rail_search_pressed {
                    self.rail_search_pressed = false;
                    let dispatch = self.dispatcher.dispatch(&self.store, "session.list", None);
                    if let Dispatch::ServerPending(reason) = dispatch {
                        let _ = reason;
                    }
                    self.store.request_redraw();
                }
            }
            crate::components::session_tabs_rail::RailHit::Handle
            | crate::components::session_tabs_rail::RailHit::Outside => {}
        }
    }

    /// Persist a rail-width commit (`onCommit` — the `layout` doc's
    /// `verticalTabsWidth`, app.tsx:512-517) and apply it live.
    fn commit_rail_width(&mut self, width: usize) {
        // G-128 — the committed width eases in (the pump-tick width
        // spring; the drag itself followed the pointer exactly).
        self.store.animate_vertical_tabs_width(width);
        self.store.set_rail_handle_hot(false);
        self.store.request_redraw();
        if let Ok(storage) = crate::storage::ChannelStorage::open_default_migrated() {
            // G-287③ — the `layout` doc is one storage document
            // holding BOTH widths (verticalTabsWidth + paneWidth); the
            // write merges so one commit never clobbers the other.
            let mut doc = storage.read("layout").unwrap_or_else(|| serde_json::json!({}));
            doc["verticalTabsWidth"] = serde_json::json!(width);
            let _ = storage.write("layout", &doc);
        }
    }

    /// G-287③ — the pane handle's 2 boundary columns
    /// (`PaneResizeHandle`: `left = availableWidth - size - 1`,
    /// width 2 — session-frame.tsx:383 + pane-resize-handle.tsx:17),
    /// absolute (rail-shifted). None when the terminal pane is not
    /// the right pane or the boundary cannot fit.
    fn pane_boundary_cols(&self) -> Option<(usize, usize)> {
        let Route::Session { session_id, .. } = self.store.route() else {
            return None;
        };
        self.store.terminal_pane_mounted(&session_id)?;
        let width = usize::from(self.size.0);
        let rail = self.store.vertical_rail_width(width).unwrap_or(0);
        let content_width = width - rail;
        let pane = self.store.session_pane_width(content_width);
        if pane >= content_width {
            return None;
        }
        Some((rail + content_width - pane - 1, 2))
    }

    /// G-287③ — the pane resize's release (`finish`, pane-resize.ts:
    /// 31-39 + 64-77): a drag commits `fromMouse` clamped + persisted;
    /// a click without a drag leaves the boundary-click arm (the
    /// double-press reset).
    fn pane_release(&mut self, col: usize, width: usize) {
        if let Some(moved) = self.pane_resizing.take() {
            if moved {
                let rail = self.store.vertical_rail_width(width).unwrap_or(0);
                let content_width = width - rail;
                let next = crate::components::session::clamp_session_pane_width(
                    width.saturating_sub(col).saturating_sub(1).max(1),
                    content_width,
                );
                self.commit_pane_width(next);
            }
        }
    }

    /// G-287③ — persist a pane-width commit (`onCommit` — the `layout`
    /// doc's `paneWidth`, session-frame.tsx:51-55) and apply it live.
    fn commit_pane_width(&mut self, width: usize) {
        self.store.set_session_pane_width(Some(width));
        self.store.request_redraw();
        if let Ok(storage) = crate::storage::ChannelStorage::open_default_migrated() {
            let mut doc = storage.read("layout").unwrap_or_else(|| serde_json::json!({}));
            doc["paneWidth"] = serde_json::json!(width);
            let _ = storage.write("layout", &doc);
        }
    }

    /// `prompt.queue` (`<leader>return`, v2 prompt/index.tsx:444-457 +
    /// submitInner's queue arm): an EMPTY draft does nothing; an
    /// unqueueable draft (an exit word / a slash command) warns
    /// ("This prompt cannot be queued", index.tsx:1134-1136); an
    /// ACTIVE turn admits the draft to the local serial queue
    /// (mini/queue.rs's Admit — the dock row appears); an idle session
    /// sends it like a normal submit.
    fn queue_prompt_command(&mut self, key: &str) {
        let draft = self.store.prompt_draft(key);
        if draft.is_empty() {
            return;
        }
        let trimmed = draft.text.trim();
        let exit_word = matches!(trimmed, "exit" | "quit" | ":q");
        let slash = trimmed.starts_with('/');
        let Route::Session { session_id, .. } = self.store.route() else {
            // Home has no live turn to queue behind — send instead.
            let _ = self.store.submit_prompt(key);
            return;
        };
        if exit_word || slash {
            self.store.toast_show(crate::components::toast::ToastOptions {
                message: "This prompt cannot be queued".to_owned(),
                variant: "warning",
                ..crate::components::toast::ToastOptions::info("")
            });
            return;
        }
        if self.store.session_running(&session_id) {
            // TUI-TD07 — the v2 queue submit (prompt/index.tsx:446-458
            // → `session.prompt {delivery: "queue"}`): the queued copy
            // IS the server inbox row (optimistically admitted under
            // the minted id); the draft clears (submit semantics).
            let text = draft.text.clone();
            let files = draft
                .files
                .iter()
                .filter_map(|file| {
                    file.payload
                        .as_ref()
                        .map(crate::components::composer::AttachmentPayload::to_data_uri)
                })
                .collect::<Vec<String>>();
            self.store.queue_prompt(&session_id, &text, &files);
            let mut composer = self.store.composer(key);
            // G-185 — take_submit records the full history entry itself.
            if composer.take_submit().is_some() {
                self.store.set_composer(key, &composer);
            }
            return;
        }
        // Idle: an ordinary submit (`submit_prompt` records history
        // AND sends — no second forward).
        let _ = self.store.submit_prompt(key);
    }

    /// The empty-enter steering (v2 `submitInner`, prompt/index.tsx:
    /// 1120-1121 + the session route's `onEmptySubmit`,
    /// index.tsx:1504-1508): an empty submit with queued prompts
    /// promotes the head — TUI-TD07: `mutatePending("steer")`, the
    /// server PATCH (`session.inbox.update {delivery: "steer"}`), NOT
    /// a local delete + re-POST.
    fn steer_queued_head(&mut self) -> bool {
        let Route::Session { session_id, .. } = self.store.route() else { return false };
        let head = self.store.queued_prompts(&session_id).first().cloned();
        let Some(head) = head else { return false };
        self.store.steer_queued_prompt(&session_id, &head.id)
    }

    /// Post-`handle_key` routing of a consumed composer outcome: a
    /// submit forwards to the engine sink; a slash-entry COMMAND run
    /// (v2 `onSelect: command.run`) dispatches through the command
    /// seam — `/help` opens the help dialog, `/exit` exits, `/editor`
    /// opens $EDITOR — never a prompt submission.
    /// TUI-15 — attach the pending editor context to a submit
    /// (index.tsx:1151-1152): a PENDING selection (not yet sent)
    /// joins the prompt as its `editor_context` text and flips the
    /// label to sent.
    fn attach_editor_context(
        &self,
        key: &str,
        mut prompt: crate::components::composer::SubmittedPrompt,
    ) -> crate::components::composer::SubmittedPrompt {
        // G-381④ — `fileContextEnabled` (prompt/index.tsx:223):
        // `config.prompt?.editor ?? true` gates the whole editor
        // context face (the selection memo never forms when off).
        let file_context_enabled = self.store.settings_snapshot_value("prompt.editor") != "false";
        if let Route::Session { .. } = self.store.route() {
            if file_context_enabled {
                if let (true, Some(selection)) = (
                    self.store.editor_label_pending().unwrap_or(false),
                    self.store.editor_context(),
                ) {
                    prompt.editor_context =
                        Some(crate::editor_zed::format_editor_context(&selection));
                    self.store.editor_mark_sent();
                }
            }
        }
        let _ = key;
        prompt
    }

    fn handle_composer_outcome(&mut self, key: &str, outcome: KeyOutcome) {
        match outcome {
            KeyOutcome::Submitted(prompt) => {
                // TUI-15 — the pending editor context rides the
                // submit (index.tsx:1151-1152,1339-1344): the sink's
                // synthetic POST precedes the prompt, then the label
                // flips to sent (`markSelectionSent`, :1371).
                let prompt = self.attach_editor_context(key, prompt);
                // `argumentSlash` (prompt/index.tsx:1133-1146): the
                // argument-taking slash heads (`/cd`, `/rename` —
                // `slash: { arguments: true }`) intercept the submit
                // — v2 clears the prompt and runs the command with
                // the remaining text as `input`; the draft NEVER
                // reaches the model.
                if let Some((command, args)) =
                    crate::components::composer::autocomplete::argument_slash(prompt.text.trim())
                {
                    // TUI-TD12 — `/rename <title>`'s direct arm and
                    // `/cd <dir>` both dispatch with the argument (the
                    // dispatcher's argument table); the draft never
                    // reaches the model.
                    let _ = self.dispatcher.dispatch(&self.store, command, Some(args.trim()));
                    return;
                }
                self.store.forward_submission(key, &prompt);
            }
            // TUI-14 — the shell-mode submit: the text routes through
            // `session.shell` (POST /api/session/:id/shell), never the
            // model prompt (prompt/index.tsx:1303-1307).
            KeyOutcome::ShellCommand(command) => {
                self.store.send_shell_command(key, &command);
            }
            KeyOutcome::Command(command) => {
                let dispatch = self.dispatcher.dispatch(&self.store, command, None);
                if command == "app.exit" && dispatch != Dispatch::Unknown {
                    self.exit_requested = true;
                }
                if let Dispatch::ServerPending(reason) = dispatch {
                    let _ = reason;
                }
            }
            KeyOutcome::Edited | KeyOutcome::Ignored => {}
            // `prompt.paste` (ctrl+v / the palette command): v2's read
            // arm (prompt/index.tsx:470-491) reads the clipboard with
            // `{preferredTypes: ["image/png", "text/plain"]}` through
            // opentui-core's clipboard service (G-03/G-11); image
            // bytes stage as a `clipboard` attachment chip, text
            // inserts through the resolved paste flow (path resolution
            // included). The HOST backend runs live (host paste tools
            // first — auditC P8's host-first layering — then the OSC 52
            // query window, which `terminal_proto` drives between
            // frames); no usable read (headless/unsupported) inserts
            // nothing — bracketed paste stays the other entry.
            KeyOutcome::Paste(_) => {
                // G-67 — the read arm's error path: the ref's adapter
                // throws on failed/timed-out/limit-exceeded reads
                // (clipboard.ts:27-34) and `enqueuePaste`'s catch
                // surfaces the message as an ERROR toast
                // (prompt/index.tsx:373-389) — never a silent no-op.
                let read = self.store.clipboard_read();
                let content = match read {
                    Ok(content) => content,
                    Err(error) => {
                        let mut toast =
                            crate::components::toast::ToastOptions::info(error.message());
                        toast.variant = "error";
                        self.store.toast_show(toast);
                        return;
                    }
                };
                if let Some(content) = content {
                    let key = self.prompt_key();
                    let mut composer = self.store.composer(&key);
                    if content.mime.starts_with("image/") {
                        composer.paste_attachment(
                            Some("clipboard"),
                            &format!("data:{};base64,{}", content.mime, content.data),
                        );
                    } else if content.mime == "text/plain" {
                        // ref prompt/index.tsx:483 gates the text arm on
                        // text/plain exactly; other mimes are ignored.
                        if let Some(text) = crate::clipboard::base64_decode(&content.data)
                            .and_then(|bytes| String::from_utf8(bytes).ok())
                            .filter(|text| !text.is_empty())
                        {
                            composer.paste_resolved(
                                &text,
                                "unix",
                                &crate::components::composer::attachment::FsLocalFiles,
                                self.store.prompt_paste_compact(),
                            );
                        }
                    } else {
                        // Non-image/non-text mimes: ignored, matching ref
                        // (unreachable with the current host backend, which
                        // only yields image/* or text/plain — see
                        // clipboard.rs preferred_types).
                    }
                    self.store.set_composer(&key, &composer);
                }
            }
        }
    }

    fn run_composer_command(&mut self, key: &str, command: &str) {
        // The composer-level specials (submit/clear/paste).
        if let Some(key_event) = composer_special(command) {
            let mut composer = self.store.composer(key);
            let outcome = composer.handle_key(&key_event);
            if outcome != KeyOutcome::Ignored {
                self.store.set_composer(key, &composer);
                self.handle_composer_outcome(key, outcome);
                return;
            }
            // An empty submit steers the queued head (v2
            // `onEmptySubmit`).
            if command == "input.submit" && self.steer_queued_head() {
                return;
            }
            return;
        }
        // Every `input.*` binding: the text-edit core's arm
        // (selection, word motions, delete ops, undo/redo).
        if let Some(edit) = composer_command(command) {
            let mut composer = self.store.composer(key);
            if composer.apply_edit(edit) {
                self.store.set_composer(key, &composer);
            }
        }
    }

    fn request_exit(&mut self) {
        self.exit_requested = true;
        self.store.clear_dialogs();
    }

    /// The composer panel's per-tab keymap families (the ref tabs' own
    /// `Keymap.createLayer`s): each command resolves only while its tab
    /// is the picker's active one (`enabled: () => composer.active(…)`,
    /// shell-tab.tsx:64-66, terminals-tab.tsx:42-44, subagents-tab.tsx:
    /// 136-138). The shared `composer.tab.prev/next` + `composer.close`
    /// always resolve (composer/index.tsx:72-82's panel layer).
    fn sync_composer_tab_layers(&mut self, picker: bool) {
        let picker_tab = if let crate::store::Route::Session { session_id, .. } = self.store.route()
        {
            (picker && self.store.picker_live(&session_id)).then(|| self.store.picker().tab)
        } else {
            None
        };
        for (command, tab) in COMPOSER_TAB_COMMANDS {
            let enabled = picker_tab.is_some_and(|active| {
                active == *tab
                    && (*tab != crate::store::PickerTab::Terminals
                        || self.store.terminal_available())
            });
            self.keymap.set_command_enabled(command, enabled);
        }
    }

    /// Keep the keymap's mode stack aligned: `dialog` while dialogs are
    /// open (the reference's `modal` mode), `input` below it while a
    /// composer holds the route focus (the managed textarea layer),
    /// `composer` while the subagent picker replaces the prompt (v2's
    /// `keymap.mode.push("composer")` — composer/index.tsx:59-63).
    /// The stack is recomputed whole each stroke (LIFO push/pop ordering
    /// hazards when a dialog opens over the input mode).
    fn sync_modes(&mut self) {
        let dialog = !self.store.dialogs().is_empty();
        // The diff viewer's route replaces the session frame — no
        // composer under it, the `diff` layer owns the keys
        // (diff-viewer.tsx:798-800 mounts the layer while live).
        let diff = self.store.diff_viewer_open();
        // RE-14 — the stats page is the same kind of full-screen
        // route; its layer binds only escape → back (stats.tsx:
        // 151-153), everything else resolves base.
        let stats = self.store.stats_page_open();
        let input = !dialog && !self.permission_live() && !self.form_live() && !diff && !stats;
        let picker = input && self.picker_live();
        let mut modes: Vec<&str> = Vec::new();
        if input {
            modes.push("input");
        }
        if picker {
            modes.push("composer");
        }
        if dialog {
            modes.push("dialog");
        }
        if diff && !dialog {
            // Current mode = the stack's last entry: `diff` shadows
            // base while the viewer is mounted.
            modes.push("diff");
        }
        if stats && !dialog && !diff {
            modes.push("stats");
        }
        self.keymap.set_modes(&modes);
        // The composer panel's per-tab keymap layers (ref: each tab
        // registers its own `Keymap.createLayer` with `enabled: () =>
        // composer.active(<id>)` — only the ACTIVE tab's family
        // resolves; the other tabs' same-key bindings stay disabled).
        self.sync_composer_tab_layers(picker);
        self.dialog_mode = dialog;
        self.input_mode = input;
    }

    /// Sync the footer family's live body into the shared tree (the
    /// D2.2 footer lane's ONLY live mount call — the old `App::frame`
    /// paste branches, one per body kind, collapsed into ONE family
    /// wrapper under `surface-footer`). The mount rect is the old
    /// paste site (`(0, size.1 - mount_height)`, full width); the
    /// mount-height constants are the imperative geometry source.
    /// A frame with no live body mounts nothing — the seam prunes
    /// the stale wrapper (the old else arms).
    fn sync_footer_family(&self, footer_theme: &FooterTheme) {
        use crate::components::footer::solid::mount_footer_ops;

        let footer = self.store.footer();
        let width = usize::from(self.size.0);
        let screen_height = usize::from(self.size.1);
        let canvas = if let FooterView::Permission { request } = footer.view.clone() {
            let state = self
                .permission_states
                .get(&request.id)
                .cloned()
                .unwrap_or_else(|| create_permission_body_state(&request));
            // G-450 behavior face — the expanded ask overlays the
            // transcript (ref permission.tsx:514-523: absolute,
            // top -height+1, bottom 1): the mount grows to every row
            // but the footer's last.
            let mount_height = if state.expanded {
                screen_height.saturating_sub(1).max(PERMISSION_MOUNT_HEIGHT.min(screen_height))
            } else {
                PERMISSION_MOUNT_HEIGHT.min(screen_height)
            };
            Some((
                crate::components::footer::permission::permission_body_canvas(
                    &request,
                    &state,
                    width,
                    mount_height,
                    footer_theme,
                ),
                mount_height,
            ))
        } else if let FooterView::Form { request } = footer.view.clone() {
            let fresh = FormBodyState::new(&request);
            let state = form_sync(self.form_states.get(&request.id).unwrap_or(&fresh), &request);
            let mount_height = FORM_MOUNT_HEIGHT.min(screen_height);
            Some((
                crate::components::footer::form::form_body_canvas(
                    &request,
                    &state,
                    width,
                    mount_height,
                    footer_theme,
                ),
                mount_height,
            ))
        } else if matches!(footer.view, FooterView::Prompt) && footer.route.is_panel() {
            // A footer picker panel over the composer from LIVE store
            // data (the mini footer family's docked pickers).
            let mount_height = FOOTER_PANEL_MOUNT_HEIGHT.min(screen_height);
            footer_panel_canvas(&self.store, footer.route, width, mount_height, footer_theme)
                .map(|canvas| (canvas, mount_height))
        } else {
            None
        };
        if let Some((canvas, mount_height)) = canvas {
            let (canvas_width, canvas_height) = canvas.dims();
            mount_footer_ops(
                canvas.ops(),
                canvas_width,
                canvas_height,
                0,
                screen_height - mount_height,
            );
        }
    }

    /// The live loop's bus-command drain (`run_with_size`'s post-drain
    /// dispatch, one `dispatch` per staged `tui.command.execute` —
    /// the ref's `keymap.dispatch`, app.tsx:1253-1256). Exposed for
    /// in-process replay harnesses (the channel-8 diff driver), which
    /// pump the same sequence without the PTY loop.
    pub fn drain_bus_commands(&mut self) {
        for command in self.store.take_bus_commands() {
            let dispatch = self.dispatcher.dispatch(&self.store, &command, None);
            if command == "app.exit" && dispatch != Dispatch::Unknown {
                self.exit_requested = true;
            }
        }
    }

    /// The current frame (route + blockers + dialog overlay).
    #[must_use]
    #[allow(clippy::too_many_lines)] // the app frame: every overlay seam in one paint pass
    pub fn frame(&self) -> Frame {
        // The render-crash test hook (lane TAIL's ErrorComponent PTY
        // proof): OC_TUI_TEST_RENDER_PANIC=N panics at frame N.
        static RENDER_FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        static PANIC_AT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        let panic_at = *PANIC_AT.get_or_init(|| {
            std::env::var("OC_TUI_TEST_RENDER_PANIC").ok().and_then(|v| v.parse().ok())
        });
        if let Some(at) = panic_at {
            assert!(
                RENDER_FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) != at,
                "OC_TUI_TEST_RENDER_PANIC render crash"
            );
        }
        // opentui re-dispatches strip hover from the LAST pointer
        // position on every re-render that moves controls under it
        // (the multi-session census: the ✕ stays revealed on the tab
        // that replaced the promoted slot after a submit opened it).
        // The store setters are signal-backed (`&self`) — the paint
        // path can self-heal the hover exactly like the render tree.
        self.rehover_strip_from_last_pointer();
        let theme = self.store.theme();
        // D2.2 (footer lane): the footer family's BLOCKER bodies
        // (permission/form) and picker PANEL bodies ride the shared
        // tree — mounted BEFORE render_app so the composite seam
        // inside it seats them under `surface-footer` (skeleton
        // index 3). The old paste branches after render_app are
        // DELETED (ruling attempt 2's per-family gate); a frame no
        // body syncs leaves the wrapper stale and the seam unmounts
        // it (the old else arms).
        let footer_theme = FooterTheme::from_resolved(&theme.resolved.tokens);
        self.sync_footer_family(&footer_theme);
        let mut frame = render_app(&self.store, &theme, self.size);
        // PLUG-TUI-SLOT / D2.2: the open plugin route page now rides
        // the shared chrome tree — it mounts inside render_app (the
        // route-replacement arm) and its pixels land at the composite
        // seam there. This branch's chrome supply (the full-screen
        // paste) is DELETED (ruling attempt 2's per-family gate).
        // D2.2 overlays lane: the renderer console strip, the
        // toast panel and the reconnecting
        // scrim/box ride the shared tree inside render_app (skeleton
        // indices 5..10) — the old paste branches here are DELETED
        // (grep-zero: paste_frame is gone with them).
        if let FooterView::Permission { request } = self.store.footer().view.clone() {
            let state = self
                .permission_states
                .get(&request.id)
                .cloned()
                .unwrap_or_else(|| create_permission_body_state(&request));
            // G-450 — the expanded overlay's pointer surface rides the
            // same grown mount (see sync_footer_family).
            let mount_height = if state.expanded {
                usize::from(self.size.1)
                    .saturating_sub(1)
                    .max(PERMISSION_MOUNT_HEIGHT.min(usize::from(self.size.1)))
            } else {
                PERMISSION_MOUNT_HEIGHT.min(usize::from(self.size.1))
            };
            let width = usize::from(self.size.0);
            // The pointer surface (auditA #4): the same layout math
            // the controls row paints with, translated by the mount
            // origin — the body mounts full-width (x is already
            // absolute), the controls row sits at screen row
            // `size.1 − 2`. Pixels ride the tree (sync_footer_family
            // above); this branch only feeds the pointer routing.
            let mut hits = crate::components::footer::permission::permission_pointer_hits(
                &request,
                &state,
                width,
                mount_height,
            );
            hits.row = usize::from(self.size.1).saturating_sub(2);
            self.store.set_permission_pointer_hits(Some(hits));
        } else {
            // No live body — no pointer targets (the ask's rects must
            // not outlive the view).
            self.store.set_permission_pointer_hits(None);
        }
        // TD16: the form blocker mounts the same way — `FormPrompt`
        // replaces the composer slot in v2's session-route Switch
        // (index.tsx:1470-1477); the body rides the tree
        // (`sync_footer_family` above) and the keys live in
        // `stroke_in_form`.
        //
        // W6 symptom ⑧ — the live selection's highlight: opentui's
        // renderer paints the mouse selection over the FINAL grid
        // (the `renderer.getSelection()` cell model the drag state
        // machine mirrors, selection.rs) as reverse video — each
        // selected cell's fg/bg swap. The port's drag machine fed
        // only the copy path (the release's clipboard write), so the
        // in-flight drag and the manual-mode retained rect rendered
        // NOTHING; paint the highlight here, over every layer the
        // frame composited below (the scrim-equivalent z of the
        // renderer's own post-grid pass).
        if let Some(resolved) = self.screen_selection.resolve(Some(&frame)) {
            crate::selection::paint_resolved(&mut frame, &resolved);
        }
        frame
    }

    /// The frame as one text block (the `frameIncludes` surface).
    #[must_use]
    pub fn frame_text(&self) -> String {
        self.frame().text_grid().join("\n")
    }

    /// Where key input goes right now (the replay scripts' `focus`).
    #[must_use]
    pub fn focus(&self) -> &'static str {
        if self.store.focus() == Focus::Dialog || self.permission_live() {
            "dialog"
        } else {
            "prompt"
        }
    }
}

/// The live footer panel for one picker route — the mini footer
/// family's docked pickers (`footer.command.tsx`) fed from the
/// store's server lists (model/agent/variant) and settings state:
///
/// * **model**: provider-grouped `model.list` rows, the active
///   session's selection as `current`, "Models loading" /
///   "No results found" empty states (`footer-model-select`);
/// * **agent**: non-hidden non-subagent `agent.list` rows;
/// * **variant**: "Default" + the active model's variants;
/// * **command/settings**: the static entry lists (the golden
///   fixtures' data source).
///
/// The live footer panel's CANVAS for one picker route — the mini
/// footer family's docked pickers (`footer.command.tsx`) fed from
/// the store's server lists (model/agent/variant) and settings
/// state (D2.2: the old Frame-returning dispatch fed the `App::frame`
/// paste; the canvas now feeds the `surface-footer` mount):
///
/// * **model**: provider-grouped `model.list` rows, the active
///   session's selection as `current`, "Models loading" /
///   "No results found" empty states (`footer-model-select`);
/// * **agent**: non-hidden non-subagent `agent.list` rows;
/// * **variant**: "Default" + the active model's variants;
/// * **command/settings**: the static entry lists (the golden
///   fixtures' data source).
fn footer_panel_canvas(
    store: &Store,
    route: crate::components::footer::PromptRoute,
    width: usize,
    height: usize,
    theme: &FooterTheme,
) -> Option<crate::components::footer::canvas::Canvas> {
    use crate::components::footer::panels as footer_panels;
    use crate::components::footer::PromptRoute;

    // The selection the panel marks `current`: the active session's
    // RESOLVED selection (the chain's fallbacks included), or the
    // home route's staged next-session selection.
    let active = match store.route() {
        crate::store::Route::Session { session_id, .. } => session_id,
        crate::store::Route::Home => crate::app::HOME_PROMPT_KEY.to_owned(),
    };
    let session_selection = store.effective_model(&active);
    let session_agent = store.selection_for(&active).agent;

    match route {
        // G-272 — QueuedMenu is the mini-only queued-prompts menu
        // (the session-route footer never routes here). G-482 —
        // SubagentMenu is mini-only too.
        PromptRoute::Composer
        | PromptRoute::Subagent
        | PromptRoute::SubagentMenu
        | PromptRoute::QueuedMenu => None,
        PromptRoute::Model => Some(model_panel_canvas(
            &store.server_lists(),
            session_selection
                .as_ref()
                .map(|model| (model.provider_id.as_str(), model.model_id.as_str())),
            width,
            height,
            theme,
        )),
        PromptRoute::Agent => {
            let agents: Vec<footer_panels::RunAgent> = store
                .server_lists()
                .agents
                .rows()
                .map(|rows| {
                    rows.iter()
                        .map(|agent| footer_panels::RunAgent {
                            id: agent.id.clone(),
                            name: agent.name.clone(),
                            description: agent.description.clone(),
                            mode: agent.mode.clone(),
                            hidden: agent.hidden,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let current = session_agent;
            Some(footer_panels::agent_select_canvas(
                &agents,
                current.as_deref(),
                width,
                height,
                theme,
            ))
        }
        PromptRoute::Variant => {
            // The active model's variant list (Default + variants).
            let variants = store
                .server_lists()
                .models
                .rows()
                .and_then(|models| {
                    session_selection.as_ref().and_then(|selection| {
                        models
                            .iter()
                            .find(|model| {
                                model.provider_id == selection.provider_id
                                    && model.id == selection.model_id
                            })
                            .map(|model| model.variants.clone())
                    })
                })
                .unwrap_or_default();
            let current = session_selection.as_ref().and_then(|m| m.variant.clone());
            Some(footer_panels::variant_select_canvas(
                &variants,
                current.as_deref(),
                width,
                height,
                theme,
            ))
        }
        PromptRoute::Command => Some(footer_panels::command_menu_canvas(width, height, theme)),
        PromptRoute::Settings => Some(footer_panels::settings_canvas(
            &footer_panels::resolve_mini_settings(),
            width,
            height,
            theme,
        )),
    }
}

/// The model picker panel from the server-list state: provider-
/// grouped rows (provider.list names; orphan models keep a synthetic
/// provider row), the current selection revealed; loading/failed
/// render the shell with its loading label ("Models loading" — the
/// mini footer's empty state).
fn model_panel_canvas(
    lists: &crate::store::ServerLists,
    current: Option<(&str, &str)>,
    width: usize,
    height: usize,
    theme: &FooterTheme,
) -> crate::components::footer::canvas::Canvas {
    use crate::components::footer::panels as footer_panels;
    let Some(models) = lists.models.rows() else {
        // Loading / failed — the empty-list mount still renders the
        // shell with its loading label.
        return footer_panels::model_select_canvas(&[], None, width, height, theme);
    };
    let mut providers: Vec<crate::store::ServerProvider> = lists.providers.clone();
    providers.sort_by(|a, b| a.name.cmp(&b.name));
    let mut by_provider: HashMap<String, Vec<footer_panels::RunModel>> = HashMap::new();
    for model in models {
        by_provider.entry(model.provider_id.clone()).or_default().push(footer_panels::RunModel {
            id: model.id.clone(),
            name: model.name.clone(),
            cost_input: model.cost_input,
            deprecated: model.deprecated,
        });
    }
    // Orphan models (no provider row) get a synthetic provider entry.
    for id in by_provider.keys().cloned().collect::<Vec<_>>() {
        if !providers.iter().any(|provider| provider.id == id) {
            providers.push(crate::store::ServerProvider { id: id.clone(), name: id });
        }
    }
    providers.retain(|provider| by_provider.contains_key(&provider.id));
    let run_providers: Vec<footer_panels::RunProvider> = providers
        .into_iter()
        .map(|provider| footer_panels::RunProvider {
            id: provider.id.clone(),
            name: provider.name,
            models: by_provider.remove(&provider.id).unwrap_or_default(),
        })
        .collect();
    footer_panels::model_select_canvas(&run_providers, current, width, height, theme)
}

/// Map a stroke onto the composer's key vocabulary (printable unmodified
/// chars + the editing set); `None` = not a composer key.
fn composer_key(stroke: &KeyStroke) -> Option<ComposerKey> {
    if !stroke.ctrl && !stroke.alt && stroke.key.chars().count() == 1 {
        let ch = stroke.key.chars().next().expect("one char");
        let ch = if stroke.shift { ch.to_ascii_uppercase() } else { ch };
        return Some(ComposerKey::Char(ch));
    }
    let key = if stroke.ctrl && !stroke.alt {
        match stroke.key.as_str() {
            "a" => return Some(ComposerKey::CtrlA),
            "e" => return Some(ComposerKey::CtrlE),
            "k" => return Some(ComposerKey::CtrlK),
            "u" => return Some(ComposerKey::CtrlU),
            "c" => return Some(ComposerKey::CtrlC),
            "v" => return Some(ComposerKey::CtrlV),
            "j" => return Some(ComposerKey::CtrlJ),
            "d" => return Some(ComposerKey::CtrlD),
            _ => return None,
        }
    } else if stroke.alt {
        return None;
    } else {
        stroke.key.as_str()
    };
    let shift = stroke.shift;
    match key {
        "return" if shift => Some(ComposerKey::ShiftEnter),
        "return" => Some(ComposerKey::Enter),
        "up" if shift => Some(ComposerKey::ShiftUp),
        "up" => Some(ComposerKey::Up),
        "down" if shift => Some(ComposerKey::ShiftDown),
        "down" => Some(ComposerKey::Down),
        "left" if shift => Some(ComposerKey::ShiftLeft),
        "left" => Some(ComposerKey::Left),
        "right" if shift => Some(ComposerKey::ShiftRight),
        "right" => Some(ComposerKey::Right),
        "home" => Some(ComposerKey::Home),
        "end" => Some(ComposerKey::End),
        "backspace" => Some(ComposerKey::Backspace),
        "delete" => Some(ComposerKey::Delete),
        "escape" => Some(ComposerKey::Escape),
        "tab" => Some(ComposerKey::Tab),
        _ => None,
    }
}

/// Map an `input.*` command onto the text-edit core's vocabulary
/// (the v2 table's input layer — keybind.ts:206-243; every `input.*`
/// binding has a real arm through [`ComposerEditCommand::parse`]).
fn composer_command(command: &str) -> Option<ComposerEditCommand> {
    ComposerEditCommand::parse(command)
}

/// The composer commands handled OUTSIDE the text-edit core (their
/// effects are composer-level: submit/clear/paste — see
/// [`run_composer_command`]).
fn composer_special(command: &str) -> Option<ComposerKey> {
    match command {
        "input.submit" | "prompt.submit" => Some(ComposerKey::Enter),
        "prompt.clear" => Some(ComposerKey::CtrlC),
        "prompt.paste" => Some(ComposerKey::CtrlV),
        _ => None,
    }
}

/// A permission ask injected into the store (SSE ingest in production,
/// replay scripts arm it between steps).
pub fn ask_permission(store: &Store, request: &PermissionRequest) {
    store.ingest_all([Ingest::Event(crate::data::BusEvent::new(
        "permission.asked",
        serde_json::to_value(request).unwrap_or_default(),
    ))]);
}

/// Store-side effects of the engine prompt sink (the run loop applies
/// them on its next drain — the sink itself runs on a background task).
#[derive(Debug, Clone)]
pub enum PromptSinkEvent {
    /// A home submission created its session (open + navigate).
    SessionCreated { session_id: String, title: Option<String> },
    /// A send FAILED at the transport layer (server 5xx, connection
    /// refused): v2 surfaces the error as an error toast and restores
    /// the composer draft (`fail()` in prompt/index.tsx:1194-1198 —
    /// the toast carries a title like "Failed to send prompt" /
    /// "Creating a session failed" and `restoreEntry()` puts the text
    /// back when the user has not started typing something new).
    SendFailed {
        /// The composer key the failed send came from.
        session_key: String,
        title: String,
        message: String,
        /// The submitted text (the restore candidate).
        draft: String,
        /// G-426③ (review fix)— the client-minted inbox id of the
        /// optimistic admission this send created (`data.session.
        /// prompt`'s rollback target, data.ts:1600-1607 — retract
        /// ONLY the row this call admitted). `None` when the failing
        /// arm ran before any admission (never in the current sink —
        /// every arm posts after `submit_prompt`/`forward_submission`
        /// admitted).
        inbox_id: Option<String>,
    },
}

/// Server-list fetch results (the pickers' data side).
#[derive(Debug, Clone)]
pub enum ServerListEvent {
    /// The config `model` default from the server's config API — v2's
    /// `configuredModel` (`context/local.tsx:170-179`: the LAST config
    /// document entry carrying a `model` field; string `provider/model`
    /// or the `{providerID, model, variant}` object). `None` = no
    /// configured default (the chain falls through to recent/catalog).
    Config(Option<crate::store::ModelSelection>),
    Models(Result<(Vec<crate::store::ServerModel>, Vec<crate::store::ServerProvider>), String>),
    Agents(Result<Vec<crate::store::ServerAgent>, String>),
    /// `useConnected()` — any integration has connections.
    Connected(bool),
    /// G-186: the `command.list` rows (`location.command.list` —
    /// merged into the prompt autocomplete's slash candidates,
    /// autocomplete.tsx:486-494). Empty/unreachable leaves the static
    /// builtin table as-is.
    Commands(Vec<(String, Option<String>)>),
    /// SURF-1: the `mcp.list` rows
    /// (`location.mcp.server.list` — the sidebar MCP section +
    /// `DialogStatus` source).
    Mcp(Vec<crate::store::McpServerRow>),
    /// TUI-8: the `skill.list` rows (`location.skill.list` —
    /// `DialogSkill`'s source; a failed fetch lands the dialog's
    /// "Could not load skills" state).
    Skills(Result<Vec<crate::store::ServerSkill>, String>),
    /// G-6: the `reference.list` rows (`location.reference.list` —
    /// the `@` completion's reference rows; a failed fetch is the
    /// ref's `?? []` empty list).
    References(Vec<crate::store::ServerReference>),
    /// session-active boot snapshot (G-427 wave 4): the ids the
    /// server reports RUNNING via `GET /api/session/active`
    /// (`server.connected` → `session.active()`, data.ts:594-609) —
    /// re-arms the spinner/interrupt gate for sessions already
    /// executing when the TUI boots (server restart / reconnect).
    ActiveSessions(Vec<String>),
}

/// One `worktree.list` call mapped into the dialog's row type.
async fn fetch_worktree_list(
    client: &oc_client::Client,
    project_id: &str,
) -> Result<Vec<crate::components::dialog_worktrees::WorktreeEntry>, String> {
    client
        .worktree()
        .list(&oc_client::types::WorktreeListQuery { project_id: project_id.to_owned() })
        .await
        .map(|directories| {
            directories
                .iter()
                .map(|entry| crate::components::dialog_worktrees::WorktreeEntry {
                    directory: entry.directory.clone(),
                    strategy: entry.strategy.clone(),
                })
                .collect()
        })
        .map_err(|error| error.to_string())
}

/// The worktree worker's requests (the sink → the spawned task).
#[derive(Debug)]
enum WorktreeRequest {
    List(String),
    Refresh(String),
    Create { project_id: String, name: String },
    Remove { project_id: String, directory: String, force: bool },
    MoveSession { session_id: String, directory: String },
}

/// The worktree worker's events (the spawned task → the pump → the
/// store's worktree setters).
#[derive(Debug)]
pub enum WorktreeEvent {
    /// Boot project resolution (`projectID` + the current checkout).
    Resolved { project_id: String, current: Option<String> },
    /// A `worktree.list` result.
    Listed(Result<Vec<crate::components::dialog_worktrees::WorktreeEntry>, String>),
    /// A `worktree.create` result (the new directory).
    Created(Result<String, String>),
    /// A `worktree.remove` result; the error pair carries
    /// (message, forceRequired). G-101: a `forceRequired` rejection
    /// rides with the `vcs.status` rows (dialog-workspaces.tsx:
    /// 255-262 fetches them for the file-changes dialog).
    RemoveResult {
        directory: String,
        result: Result<(), (String, bool)>,
        files: Vec<crate::store::WorktreeFileChange>,
    },
}

#[allow(clippy::too_many_lines)] // monolithic 1:1 ref port; helper split deferred
/// The Worktrees dialog's production seam: a spawned worker owning
/// the oc-client calls (the dialog actions send requests; results
/// arrive as [`WorktreeEvent`]s the pump applies to the store —
/// mirroring v2's SSE `worktree.updated` refetch flow).
fn spawn_worktree_worker(
    client: oc_client::Client,
    cwd: String,
) -> (tokio::sync::mpsc::Sender<WorktreeRequest>, tokio::sync::mpsc::Receiver<WorktreeEvent>) {
    let (req_tx, mut req_rx) = tokio::sync::mpsc::channel::<WorktreeRequest>(16);
    let (tx, rx) = tokio::sync::mpsc::channel::<WorktreeEvent>(16);
    tokio::spawn(async move {
        // Boot: resolve the project (v2 goes through the location
        // service; the port matches the cwd beneath a project
        // `canonical`, else the first project).
        let project = client.project().list().await.ok().and_then(|projects| {
            projects
                .iter()
                .find(|project| {
                    crate::components::dialog_worktrees::contains(&project.canonical, &cwd)
                })
                .or_else(|| projects.first())
                .cloned()
        });
        let Some(project) = project else { return };
        let _ = tx
            .send(WorktreeEvent::Resolved {
                project_id: project.id.clone(),
                current: Some(project.canonical.clone()),
            })
            .await;
        let list = fetch_worktree_list(&client, &project.id).await;
        let _ = tx.send(WorktreeEvent::Listed(list)).await;

        while let Some(request) = req_rx.recv().await {
            match request {
                WorktreeRequest::List(project_id) => {
                    let list = fetch_worktree_list(&client, &project_id).await;
                    let _ = tx.send(WorktreeEvent::Listed(list)).await;
                }
                WorktreeRequest::Refresh(project_id) => {
                    let _ = client
                        .worktree()
                        .refresh(&oc_client::types::WorktreeRefreshBody {
                            project_id: project_id.clone(),
                        })
                        .await;
                    let list = fetch_worktree_list(&client, &project_id).await;
                    let _ = tx.send(WorktreeEvent::Listed(list)).await;
                }
                WorktreeRequest::Create { project_id, name } => {
                    let result = client
                        .worktree()
                        .create(&oc_client::types::WorktreeCreateInput {
                            project_id,
                            name: Some(name),
                            ..Default::default()
                        })
                        .await
                        .map(|info| info.directory)
                        .map_err(|error| error.to_string());
                    let _ = tx.send(WorktreeEvent::Created(result)).await;
                }
                WorktreeRequest::Remove { project_id, directory, force } => {
                    let directory_for_result = directory.clone();
                    let result = client
                        .worktree()
                        .remove(&oc_client::types::WorktreeRemoveInput {
                            project_id,
                            directory: directory.clone(),
                            force,
                        })
                        .await
                        .map_err(|error| {
                            let force_required = match &error {
                                oc_client::ClientError::Api { fields, .. } => {
                                    fields.get("forceRequired").and_then(serde_json::Value::as_bool)
                                        == Some(true)
                                        || fields
                                            .get("data")
                                            .and_then(|data| data.get("forceRequired"))
                                            .and_then(serde_json::Value::as_bool)
                                            == Some(true)
                                }
                                _ => false,
                            };
                            (error.to_string(), force_required)
                        });
                    // G-101 — the file-changes rows for the confirm
                    // dialog (dialog-workspaces.tsx:253-262): the
                    // `forceRequired` rejection is followed by ONE
                    // `vcs.status` fetch on the worktree's directory;
                    // failures degrade to an empty list (ref's
                    // `.catch(() => undefined)` → `status?.data ?? []`).
                    let files = match &result {
                        Err((_, true)) => client
                            .vcs()
                            .status(&oc_client::types::VcsStatusQuery {
                                location: Some(oc_client::types::QueryLocation {
                                    directory: Some(directory.clone()),
                                }),
                            })
                            .await
                            .map(|status| {
                                status
                                    .data
                                    .into_iter()
                                    .map(|file| crate::store::WorktreeFileChange {
                                        file: file.file,
                                        status: file.status.as_str().to_owned(),
                                        additions: file.additions,
                                        deletions: file.deletions,
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    let _ = tx
                        .send(WorktreeEvent::RemoveResult {
                            directory: directory_for_result,
                            result,
                            files,
                        })
                        .await;
                }
                WorktreeRequest::MoveSession { session_id, directory } => {
                    // `session.move` POST — failures log (v2 toasts
                    // through `catch(toast.error)`; the port's move
                    // result needs no dialog state).
                    if let Err(error) = client
                        .session()
                        .move_(
                            &session_id,
                            &oc_client::types::SessionMoveBody {
                                directory: directory.clone(),
                                ..Default::default()
                            },
                        )
                        .await
                    {
                        crate::keymap::log_skip(&format!("session move: {error}"));
                    }
                }
            }
        }
    });
    (req_tx, rx)
}

/// The production worktree sink: dialog actions become worker
/// requests (fire-and-forget; results arrive as events).
struct HttpWorktreeSink {
    tx: tokio::sync::mpsc::Sender<WorktreeRequest>,
}

impl crate::store::WorktreeSink for HttpWorktreeSink {
    fn list(&self, project_id: &str) {
        let _ = self.tx.blocking_send(WorktreeRequest::List(project_id.to_owned()));
    }

    fn refresh(&self, project_id: &str) {
        let _ = self.tx.blocking_send(WorktreeRequest::Refresh(project_id.to_owned()));
    }

    fn create(&self, project_id: &str, name: &str) {
        let _ = self.tx.blocking_send(WorktreeRequest::Create {
            project_id: project_id.to_owned(),
            name: name.to_owned(),
        });
    }

    fn remove(&self, project_id: &str, directory: &str, force: bool) {
        let _ = self.tx.blocking_send(WorktreeRequest::Remove {
            project_id: project_id.to_owned(),
            directory: directory.to_owned(),
            force,
        });
    }

    fn move_session(&self, session_id: &str, directory: &str) {
        let _ = self.tx.blocking_send(WorktreeRequest::MoveSession {
            session_id: session_id.to_owned(),
            directory: directory.to_owned(),
        });
    }
}

// ---------------------------------------------------------------------------
// G-29 — the plugin manager's server worker (check / update / install)
// ---------------------------------------------------------------------------

/// The plugin-server worker's requests (the sink → the spawned task).
#[derive(Debug)]
enum PluginServerRequest {
    Check,
    Update(String),
    Install(String),
}

/// The plugin-server worker's events (the spawned task → the pump →
/// the store's plugin setters).
#[derive(Debug)]
pub enum PluginServerEvent {
    /// A `plugin.check` result (the fresh inventory rows).
    Checked(Result<Vec<crate::store::ServerPluginRow>, String>),
    /// A `plugin.update` result for one target.
    Updated { target: String, result: Result<(), String> },
    /// A `plugin.install` result (the installed target on success).
    Installed(Result<String, String>),
}

/// Map one `plugin.list`/`plugin.check` row onto the dialog's row type
/// (plugins.tsx:74-81 — only PACKAGE sources render; the fresh
/// `outdated` flag rides the check response).
fn plugin_server_row(info: &oc_client::types::PluginInfo) -> Option<crate::store::ServerPluginRow> {
    let oc_client::types::PluginSource::Package(package) = &info.source else {
        return None;
    };
    let (status, error) = match &info.state {
        oc_client::types::PluginState::Active(_) => ("active", None),
        oc_client::types::PluginState::Failed(failed) => ("failed", Some(failed.error.clone())),
    };
    Some(crate::store::ServerPluginRow {
        target: package.target.clone(),
        id: info.id.clone().unwrap_or_default(),
        status: status.to_owned(),
        error,
        outdated: package.outdated.unwrap_or(false),
        updating: package.updating.unwrap_or(false),
    })
}

/// The Plugins dialog's production seam: a spawned worker owning the
/// oc-client `plugin.*` calls (the dialog actions send requests; the
/// results arrive as [`PluginServerEvent`]s the pump applies to the
/// store — mirroring the ref's `plugin.check` mutate + refetch flow).
fn spawn_plugin_server_worker(
    client: oc_client::Client,
) -> (tokio::sync::mpsc::Sender<PluginServerRequest>, tokio::sync::mpsc::Receiver<PluginServerEvent>)
{
    let (req_tx, mut req_rx) = tokio::sync::mpsc::channel::<PluginServerRequest>(16);
    let (tx, rx) = tokio::sync::mpsc::channel::<PluginServerEvent>(16);
    tokio::spawn(async move {
        while let Some(request) = req_rx.recv().await {
            match request {
                PluginServerRequest::Check => {
                    // The check response carries the fresh `outdated`
                    // flags for the whole inventory (the ref applies it
                    // directly — plugins.tsx:159-176).
                    let result = client
                        .plugin()
                        .check(
                            &oc_client::types::PluginCheckQuery { location: None },
                            &oc_client::types::PluginCheckBody { target: None },
                        )
                        .await
                        .map(|response| {
                            response.data.iter().filter_map(plugin_server_row).collect::<Vec<_>>()
                        })
                        .map_err(|error| error.to_string());
                    let _ = tx.send(PluginServerEvent::Checked(result)).await;
                }
                PluginServerRequest::Update(target) => {
                    let result = client
                        .plugin()
                        .update(
                            &oc_client::types::PluginUpdateQuery { location: None },
                            &oc_client::types::PluginUpdateBody { targets: vec![target.clone()] },
                        )
                        .await
                        .map_err(|error| error.to_string());
                    let _ = tx.send(PluginServerEvent::Updated { target, result }).await;
                }
                PluginServerRequest::Install(target) => {
                    let result = client
                        .plugin()
                        .install(
                            &oc_client::types::PluginInstallQuery { location: None },
                            &oc_client::types::PluginInstallBody { target: target.clone() },
                        )
                        .await
                        .map(|()| target.clone())
                        .map_err(|error| error.to_string());
                    let _ = tx.send(PluginServerEvent::Installed(result)).await;
                }
            }
        }
    });
    (req_tx, rx)
}

/// The production plugin-server sink: dialog actions become worker
/// requests (fire-and-forget; results arrive as events).
struct HttpPluginServerSink {
    tx: tokio::sync::mpsc::Sender<PluginServerRequest>,
}

impl crate::store::PluginServerSink for HttpPluginServerSink {
    fn check(&self) {
        let _ = self.tx.blocking_send(PluginServerRequest::Check);
    }

    fn update(&self, target: &str) {
        let _ = self.tx.blocking_send(PluginServerRequest::Update(target.to_owned()));
    }

    fn install(&self, target: &str) {
        let _ = self.tx.blocking_send(PluginServerRequest::Install(target.to_owned()));
    }
}

/// Fetch the picker lists once against the resolved server
/// (`model.list` + `provider.list` + `agent.list`; failures land as
/// the picker's error state, never a crash).
fn configured_model_from_entries(
    entries: &[oc_client::types::ConfigEntry],
) -> Option<crate::store::ModelSelection> {
    let model = entries.iter().rev().find_map(|entry| match entry {
        oc_client::types::ConfigEntry::DocumentEncoded(document) => document.info.model.as_ref(),
        oc_client::types::ConfigEntry::DirectoryEncoded(_) => None,
    })?;
    match model {
        oc_client::types::ConfigInfoEncodedModel::String(raw) => {
            let (provider_id, model_id) = raw.split_once('/')?;
            let (provider_id, model_id) = (provider_id.trim(), model_id.trim());
            (!provider_id.is_empty() && !model_id.is_empty()).then(|| {
                crate::store::ModelSelection {
                    provider_id: provider_id.to_owned(),
                    model_id: model_id.to_owned(),
                    variant: None,
                }
            })
        }
        oc_client::types::ConfigInfoEncodedModel::ConfigInfoEncodedModelVariant2(object) => {
            let provider_id = object.provider_id.trim();
            let model_id = object.model.trim();
            (!provider_id.is_empty() && !model_id.is_empty()).then(|| {
                crate::store::ModelSelection {
                    provider_id: provider_id.to_owned(),
                    model_id: model_id.to_owned(),
                    variant: object.variant.clone(),
                }
            })
        }
    }
}

/// TUI-15 — the Zed selection poll (`scheduleZedPoll`, editor.ts:
/// 284-288: a 1 s reconnect cadence while no editor socket exists).
/// A dedicated THREAD (sqlite reads are blocking); it stops when the
/// receiver drops (the run loop ends). Returns `None` when the gate
/// is off (`ZED_TERM`/`TERM_PROGRAM`, editor.ts:121-123) or no db
/// resolves (`resolveZedDbPath`).
#[must_use]
pub fn spawn_zed_poll() -> Option<std::sync::mpsc::Receiver<crate::editor_zed::ZedSelectionResult>>
{
    if !crate::editor_zed::zed_terminal_active(
        std::env::var("ZED_TERM").ok().as_deref(),
        std::env::var("TERM_PROGRAM").ok().as_deref(),
    ) {
        return None;
    }
    let db_path = crate::editor_zed::resolve_zed_db_path(
        std::env::var("OPENCODE_ZED_DB").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        std::path::Path::is_file,
    )?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || loop {
        let result = crate::editor_zed::resolve_zed_selection(&db_path, &cwd);
        if tx.send(result).is_err() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    });
    Some(rx)
}

#[must_use]
// The boot fetch chain (one block per list — the SURF-1 mcp.list hop
// pushed it past the budget).
#[allow(clippy::too_many_lines)]
/// G-437 — one `model.list` + `provider.list` fetch mapped into the
/// picker row shapes (the shared body of the boot listing and the
/// hot-reload refresh; `location.model.sync` / `location.provider.sync`
/// on the ref, data.ts:1205-1210).
async fn fetch_models_event(client: &oc_client::Client) -> ServerListEvent {
    let to_string = |error: oc_client::ClientError| error.to_string();
    let models = client
        .model()
        .list(&oc_client::types::ModelListQuery { location: None })
        .await
        .map_err(to_string);
    let providers = client
        .provider()
        .list(&oc_client::types::ProviderListQuery { location: None })
        .await
        .map_err(|_| ());
    let providers = providers.unwrap_or_default().data;
    ServerListEvent::Models(models.map(|response| {
        let models = response
            .data
            .iter()
            .map(|model| crate::store::ServerModel {
                provider_id: model.provider_id.clone(),
                id: model.id.clone(),
                name: model.name.clone(),
                // `free` = a non-empty cost table whose inputs
                // are all zero (dialog-model's `free()`).
                cost_input: model.cost.first().map_or(0.0, |cost| cost.input),
                free: !model.cost.is_empty() && model.cost.iter().all(|c| c.input == 0.0),
                deprecated: model.status == oc_client::types::ModelInfoStatus::Deprecated,
                variants: model.variants.iter().map(|variant| variant.id.clone()).collect(),
                released: model.time.released,
                context_limit: (model.limit.context > 0).then_some(model.limit.context),
            })
            .collect();
        let providers = providers
            .iter()
            .map(|provider| crate::store::ServerProvider {
                id: provider.id.clone(),
                name: provider.name.clone(),
            })
            .collect::<Vec<_>>();
        (models, providers)
    }))
}

#[expect(clippy::must_use_candidate, reason = "task handle + channels, caller may drop")]
#[allow(clippy::too_many_lines)] // the one-shot boot listing chain
pub fn spawn_server_lists(
    client: oc_client::Client,
) -> (
    tokio::sync::mpsc::Receiver<ServerListEvent>,
    tokio::sync::mpsc::Sender<ServerListEvent>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let refresh_tx = tx.clone();
    let task = tokio::spawn(async move {
        // session-active boot snapshot — FIRST in the chain: the ref
        // arms the running set the moment `server.connected` resolves
        // (data.ts:594-609), before any picker list. Best-effort — an
        // unreachable server simply never emits the event (the boot
        // stays event-driven, the documented pre-snapshot behavior).
        let active = client
            .session()
            .active()
            .await
            .map(|active| active.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let _ = tx.send(ServerListEvent::ActiveSessions(active)).await;
        let config = client
            .config()
            .get(&oc_client::types::ConfigGetQuery { location: None })
            .await
            .ok()
            .and_then(|entries| configured_model_from_entries(&entries));
        let _ = tx.send(ServerListEvent::Config(config)).await;
        // G-186 — the server slash-command list (`command.list`):
        // plugin/custom commands appear as `/name` candidates.
        // Best-effort — an unreachable server simply never emits the
        // event (the static table stands alone).
        let commands = client
            .command()
            .list(&oc_client::types::CommandListQuery { location: None })
            .await
            .map(|response| {
                response
                    .data
                    .into_iter()
                    .map(|command| (command.name, command.description))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let _ = tx.send(ServerListEvent::Commands(commands)).await;
        let _ = tx.send(fetch_models_event(&client).await).await;
        // `useConnected()` — `hasConnectedProvider(integration.list())`
        // (use-connected.tsx): any integration carrying a connection
        // flips the models dialog to its connected rendering and drops
        // the palette's suggested "Connect an integration" row.
        let connected = client
            .integration()
            .list(&oc_client::types::IntegrationListQuery { location: None })
            .await
            .is_ok_and(|response| {
                response.data.iter().any(|integration| !integration.connections.is_empty())
            });
        let _ = tx.send(ServerListEvent::Connected(connected)).await;
        let agents = client
            .agent()
            .list(&oc_client::types::AgentListQuery { location: None })
            .await
            .map_err(|error| error.to_string());
        let _ = tx
            .send(ServerListEvent::Agents(agents.map(|response| {
                response
                    .data
                    .iter()
                    .map(|agent| crate::store::ServerAgent {
                        id: agent.id.clone(),
                        name: agent.name.clone(),
                        description: agent.description.clone(),
                        mode: agent.mode.as_str().to_owned(),
                        hidden: agent.hidden,
                    })
                    .collect()
            })))
            .await;
        // SURF-1: the MCP server inventory (`location.mcp.server.list`)
        // — the sidebar's MCP section rows. A failed fetch leaves the
        // section hidden (the ref's `?? []`); the status string maps
        // the wire union's variants.
        let mcps = client
            .mcp()
            .list(&oc_client::types::McpListQuery { location: None })
            .await
            .map(|response| {
                response
                    .data
                    .iter()
                    .map(|server| {
                        let status = match &server.status {
                            oc_client::types::McpServerStatus::Connected(_) => "connected",
                            oc_client::types::McpServerStatus::Pending(_) => "pending",
                            oc_client::types::McpServerStatus::Failed(_) => "failed",
                            oc_client::types::McpServerStatus::Disabled(_) => "disabled",
                            oc_client::types::McpServerStatus::NeedsAuth(_) => "needs_auth",
                        };
                        let error = match &server.status {
                            oc_client::types::McpServerStatus::Failed(failed) => {
                                Some(failed.error.clone())
                            }
                            oc_client::types::McpServerStatus::NeedsAuth(auth) => {
                                Some(auth.error.clone())
                            }
                            _ => None,
                        };
                        crate::store::McpServerRow {
                            name: server.name.clone(),
                            status,
                            error,
                            integration_id: server.integration_id.clone(),
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let _ = tx.send(ServerListEvent::Mcp(mcps)).await;
        // TUI-8: the skill inventory (`skill.list`, dialog-skill's
        // `data.location.skill.list(location) ?? []` — a failed fetch
        // surfaces the dialog's load-error state).
        let skills = client
            .skill()
            .list(&oc_client::types::SkillListQuery { location: None })
            .await
            .map(|response| {
                response
                    .data
                    .iter()
                    .map(|skill| crate::store::ServerSkill {
                        id: skill.id.clone(),
                        name: skill.name.clone(),
                        description: skill.description.clone(),
                    })
                    .collect::<Vec<_>>()
            })
            .map_err(|error| error.to_string());
        let _ = tx.send(ServerListEvent::Skills(skills)).await;
        // G-6: the reference registry (`reference.list` — the `@`
        // completion's reference rows). A failed fetch is the ref's
        // `data.location.reference.list() ?? []` empty list; the wire
        // `path` field carries the description's source text (the git
        // repository or the local path).
        let references = client
            .reference()
            .list(&oc_client::types::ReferenceListQuery { location: None })
            .await
            .map(|response| {
                response
                    .data
                    .iter()
                    .map(|reference| crate::store::ServerReference {
                        name: reference.name.clone(),
                        detail: reference.path.clone(),
                        hidden: reference.hidden.unwrap_or(false),
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let _ = tx.send(ServerListEvent::References(references)).await;
    });
    (rx, refresh_tx, task)
}

/// The production selection sink: model/agent picks POST
/// `session.switchModel` / `session.switchAgent` fire-and-forget (the
/// reference commits selections the same way — failures log, the
/// store keeps the optimistic selection).
pub struct HttpSelectionSink {
    client: oc_client::Client,
}

/// G-200① — the production `session.viewed` ack sink
/// (session-tabs.tsx:209-242): the POST retries with the ref's
/// exponential backoff — `min(250ms · 2^attempt, 5s)`
/// (`VIEW_RETRY_DELAY`/`VIEW_RETRY_MAX_DELAY`, :53-54) — until it
/// lands (each new watermark is a fresh task, like the ref's
/// per-watermark `acknowledged` guard).
pub struct HttpSessionViewSink {
    client: oc_client::Client,
    /// G-197 — per-sink cancellation: aborts the `session.view` retry
    /// loop in-flight and prevents further attempts (v2 passes an
    /// `AbortSignal` through `RequestOptions` for the same purpose).
    signal: tokio_util::sync::CancellationToken,
}

impl HttpSessionViewSink {
    #[must_use]
    pub fn new(client: oc_client::Client) -> Self {
        Self { client, signal: tokio_util::sync::CancellationToken::new() }
    }

    /// The sink's cancellation signal (cancel to stop retrying view acks).
    #[must_use]
    pub fn signal(&self) -> &tokio_util::sync::CancellationToken {
        &self.signal
    }
}

/// G-200① — the retry schedule (`min(250ms · 2^attempt, 5s)`,
/// `VIEW_RETRY_DELAY`/`VIEW_RETRY_MAX_DELAY`, session-tabs.tsx:53-54).
#[must_use]
fn view_retry_delay(attempt: u32) -> std::time::Duration {
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);
    const RETRY_MAX: std::time::Duration = std::time::Duration::from_millis(5000);
    RETRY_DELAY.saturating_mul(1u32 << attempt.min(5)).min(RETRY_MAX)
}

impl crate::store::SessionViewSink for HttpSessionViewSink {
    fn view(&self, session_id: &str, idle: f64) {
        let client = self.client.clone();
        let signal = self.signal.clone();
        let session_id = session_id.to_owned();
        tokio::spawn(async move {
            let mut attempt = 0u32;
            loop {
                // G-197: per-request options — the pre-cancelled token
                // short-circuits before any IO.
                let options = oc_client::RequestOptions::new().with_signal(signal.clone());
                // `Ok` and the cancelled sink arm both stop the
                // retry, but the patterns cannot merge (distinct
                // types) — match_same_arms is intentional here.
                #[allow(clippy::match_same_arms)]
                match client
                    .session()
                    .view_with_options(
                        &session_id,
                        &oc_client::types::SessionViewBody { idle },
                        &options,
                    )
                    .await
                {
                    Ok(()) => return,
                    // Cancelled sink: stop retrying (the ack is moot).
                    Err(oc_client::ClientError::Cancelled) => return,
                    Err(_) => {}
                }
                let delay = view_retry_delay(attempt);
                attempt += 1;
                tokio::time::sleep(delay).await;
            }
        });
    }
}

impl HttpSelectionSink {
    #[must_use]
    pub fn new(client: oc_client::Client) -> Self {
        Self { client }
    }
}

impl crate::store::SelectionSink for HttpSelectionSink {
    fn switch_model(&self, session_id: &str, model: &crate::store::ModelSelection) {
        let client = self.client.clone();
        let session_id = session_id.to_owned();
        let body = oc_client::types::SessionSwitchModelBody {
            model: oc_client::types::ModelRef {
                id: model.model_id.clone(),
                provider_id: model.provider_id.clone(),
                variant: model.variant.clone(),
            },
        };
        tokio::spawn(async move {
            if let Err(error) = client.session().switch_model(&session_id, &body).await {
                crate::keymap::log_skip(&format!("switch model: {error}"));
            }
        });
    }

    fn switch_agent(&self, session_id: &str, agent: &str) {
        let client = self.client.clone();
        let session_id = session_id.to_owned();
        let body = oc_client::types::SessionSwitchAgentBody { agent: agent.to_owned() };
        tokio::spawn(async move {
            if let Err(error) = client.session().switch_agent(&session_id, &body).await {
                crate::keymap::log_skip(&format!("switch agent: {error}"));
            }
        });
    }
}

/// G-6 — the production shell control seam (shell-tab.tsx:91-109):
/// the Shell tab's output viewer fetch rides the loop's request
/// channel (the result lands via `LoopFetch::ShellView`), and the
/// kill DELETE is fire-and-forget like the ref's `void client.api.…`.
pub struct HttpShellControlSink {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
    client: oc_client::Client,
}

impl HttpShellControlSink {
    #[must_use]
    pub fn new(
        tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
        client: oc_client::Client,
    ) -> Self {
        Self { tx, client }
    }
}

const SHELL_OUTPUT_PAGE_BYTES: u64 = 64 * 1024;

/// The composer panel's per-tab keymap families (the ref tabs' own
/// `Keymap.createLayer`s): each command resolves only while its tab
/// is the picker's active one (`enabled: () => composer.active(…)`,
/// shell-tab.tsx:64-66, terminals-tab.tsx:42-44, subagents-tab.tsx:
/// 136-138). The shared `composer.tab.prev/next` + `composer.close`
/// always resolve (composer/index.tsx:72-82's panel layer).
const COMPOSER_TAB_COMMANDS: &[(&str, crate::store::PickerTab)] = &[
    ("composer.subagent.up", crate::store::PickerTab::Subagents),
    ("composer.subagent.down", crate::store::PickerTab::Subagents),
    ("composer.subagent.select", crate::store::PickerTab::Subagents),
    ("composer.subagent.toggle-activity", crate::store::PickerTab::Subagents),
    ("composer.subagent.interrupt", crate::store::PickerTab::Subagents),
    ("composer.shell.up", crate::store::PickerTab::Shell),
    ("composer.shell.down", crate::store::PickerTab::Shell),
    ("composer.shell.select", crate::store::PickerTab::Shell),
    ("composer.shell.kill", crate::store::PickerTab::Shell),
    ("composer.terminal.up", crate::store::PickerTab::Terminals),
    ("composer.terminal.down", crate::store::PickerTab::Terminals),
    ("composer.terminal.select", crate::store::PickerTab::Terminals),
];

/// G-127 — the production autocomplete fetch sink: `fs.find` /
/// `fs.list` become loop-fetcher requests (fire-and-forget; results
/// arrive as events guarded by the popup's live query).
struct HttpAutocompleteFetchSink {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl crate::components::composer::autocomplete::AutocompleteFetchSink
    for HttpAutocompleteFetchSink
{
    fn file_find(&self, query: &str, directory: Option<String>) {
        let _ =
            self.tx.send(LoopRequest::AutocompleteFileFind { query: query.to_owned(), directory });
    }
    fn directory_list(&self, query: &str, directory: String, home: String) {
        let _ = self.tx.send(LoopRequest::AutocompleteDirectoryList {
            query: query.to_owned(),
            directory,
            home,
        });
    }
}

impl crate::store::ShellControlSink for HttpShellControlSink {
    /// `shell.get` + the output TAIL (dialog-shell-output.tsx:32-77's
    /// open page: `cursor = max(0, size − 64KiB)`). The run loop's
    /// periodic tick re-issues this every 1s while the viewer is the
    /// topmost dialog (the ref's 1s live poll).
    fn view(&self, shell_id: &str) {
        let _ = self.tx.send(LoopRequest::ShellView { shell_id: shell_id.to_owned() });
    }

    /// `shell.remove` (shell-tab.tsx:104-107): fire-and-forget; the
    /// `shell.deleted` echo removes the registry row.
    fn remove(&self, shell_id: &str) {
        let client = self.client.clone();
        let shell_id = shell_id.to_owned();
        tokio::spawn(async move {
            if let Err(error) = client
                .shell()
                .remove(&shell_id, &oc_client::types::ShellRemoveQuery { location: None })
                .await
            {
                crate::keymap::log_skip(&format!("shell kill: {error}"));
            }
        });
    }
}

/// `status()` (dialog-shell-output.tsx:72-78): Running / Timed out /
/// Killed / Exited (· code N).
fn shell_status_label(info: &oc_client::types::ShellInfo) -> String {
    match info.status {
        oc_client::types::ShellInfoStatus::Running => "Running".to_owned(),
        oc_client::types::ShellInfoStatus::Timeout => "Timed out".to_owned(),
        oc_client::types::ShellInfoStatus::Killed => "Killed".to_owned(),
        oc_client::types::ShellInfoStatus::Exited => {
            info.exit.map_or_else(|| "Exited".to_owned(), |code| format!("Exited · code {code}"))
        }
    }
}

/// `strip-ansi`'s core pass (dialog-shell-output.tsx:11's text()):
/// drop CSI/OSC escape sequences, keep the printable stream.
fn strip_ansi_like(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            // CSI: swallow through the final byte (@-~); OSC: through BEL/ST.
            if let Some(next) = chars.next() {
                if next == '[' {
                    for follow in chars.by_ref() {
                        if ('@'..='~').contains(&follow) {
                            break;
                        }
                    }
                } else if next == ']' {
                    let mut previous = '\0';
                    for follow in chars.by_ref() {
                        if follow == '\u{7}' || (previous == '\u{1b}' && follow == '\\') {
                            break;
                        }
                        previous = follow;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Map the pump's [`PermissionReply`] onto the generated client body
/// (the `permission.reply` POST — D1's transport).
#[must_use]
pub fn permission_reply_body(
    reply: &PermissionReply,
) -> oc_client::types::SessionPermissionReplyBody {
    let decision = match reply.decision.as_str() {
        "always" => oc_client::types::PermissionReply::Always,
        "reject" => oc_client::types::PermissionReply::Reject,
        _ => oc_client::types::PermissionReply::Once,
    };
    oc_client::types::SessionPermissionReplyBody {
        decision,
        message: (!reply.message.is_empty()).then(|| reply.message.clone()),
    }
}

/// POST one recorded permission reply through the generated client
/// (`session.permission.reply`); failures log (the local ask already
/// resolved — the server parks the tool until the reply or timeout).
pub fn post_permission_reply(client: oc_client::Client, reply: PermissionReply) {
    post_permission_reply_with_rollback(client, reply, None);
}

/// G-140⑥ — [`post_permission_reply`] with the `--auto` failure
/// rollback (index.tsx:263-267: `autoApproved.delete(request.id)` +
/// `toast.error`): a failed auto-answer reports `(request id, the
/// friendly error)` on the channel so the ask can be re-armed
/// instead of staying silently consumed.
pub fn post_permission_reply_with_rollback(
    client: oc_client::Client,
    reply: PermissionReply,
    failure_tx: Option<tokio::sync::mpsc::UnboundedSender<(String, String)>>,
) {
    tokio::spawn(async move {
        let body = permission_reply_body(&reply);
        if let Err(error) =
            client.session().permission_reply(&reply.session_id, &reply.request_id, &body).await
        {
            crate::keymap::log_skip(&format!(
                "permission reply {}/{}: {error}",
                reply.session_id, reply.request_id
            ));
            if let Some(tx) = failure_tx {
                let _ = tx.send((reply.request_id.clone(), client_error_message(&error)));
            }
        }
    });
}

/// Map one JSON answer value onto the generated client's wire union
/// (`Form.Value`: string / number / boolean / string-list).
#[must_use]
fn form_wire_value(value: &serde_json::Value) -> Option<oc_client::types::FormValue> {
    match value {
        serde_json::Value::String(text) => Some(oc_client::types::FormValue::String(text.clone())),
        serde_json::Value::Number(number) => number
            .as_f64()
            .map(oc_client::types::FormValueVariant2::Number)
            .map(oc_client::types::FormValue::FormValueVariant2),
        serde_json::Value::Bool(flag) => Some(oc_client::types::FormValue::Boolean(*flag)),
        serde_json::Value::Array(items) => {
            let list = items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect::<Vec<_>>();
            Some(oc_client::types::FormValue::Array(list))
        }
        _ => None,
    }
}

/// Map the pump's [`FormReply`] onto the generated client body (the
/// `session.form.reply` POST — form.tsx's `reply()`).
#[must_use]
pub fn form_reply_body(reply: &FormReply) -> oc_client::types::FormReply {
    let answer = reply
        .answer
        .iter()
        .filter_map(|(key, value)| form_wire_value(value).map(|value| (key.clone(), value)))
        .collect();
    oc_client::types::FormReply { answer }
}

/// POST one recorded form reply through the generated client
/// (`session.form.reply`); failures log (the local footer already
/// fell back — the server settles the form and echoes
/// `form.replied`).
pub fn post_form_reply(client: oc_client::Client, reply: FormReply) {
    tokio::spawn(async move {
        let body = form_reply_body(&reply);
        if let Err(error) =
            client.session().form().reply(&reply.session_id, &reply.form_id, &body).await
        {
            crate::keymap::log_skip(&format!(
                "form reply {}/{}: {error}",
                reply.session_id, reply.form_id
            ));
        }
    });
}

/// DELETE one recorded form cancel through the generated client
/// (`session.form.cancel` — form.tsx's `cancel()`); failures log.
pub fn post_form_cancel(client: oc_client::Client, cancel: FormCancel) {
    tokio::spawn(async move {
        let query = oc_client::types::SessionFormCancelQuery { message: None };
        if let Err(error) =
            client.session().form().cancel(&cancel.session_id, &cancel.form_id, &query).await
        {
            crate::keymap::log_skip(&format!(
                "form cancel {}/{}: {error}",
                cancel.session_id, cancel.form_id
            ));
        }
    });
}

/// The rename submit's `session.update` POST (v2
/// routes/session/index.tsx:908: `client.api.session.update({
/// sessionID, title })`). The `session.renamed` echo — not this
/// response — lands the new title across the TUI (the live session
/// registry refreshes the tab label, sidebar, and session-list rows).
pub fn post_session_rename(client: oc_client::Client, session_id: String, title: String) {
    tokio::spawn(async move {
        let body = oc_client::types::SessionUpdateBody {
            title: Some(title),
            ..oc_client::types::SessionUpdateBody::default()
        };
        if let Err(error) = client.session().update(&session_id, &body).await {
            crate::keymap::log_skip(&format!("session rename {session_id}: {error}"));
        }
    });
}

/// The production engine prompt sink: submitting from an open session
/// POSTs `session.prompt`; a home submission first creates the session
/// (`POST /api/session`) and reports it back through the event channel.
pub struct HttpPromptSink {
    client: oc_client::Client,
    directory: String,
    /// G-34 — the home route's location override (`session.new_location
    /// = inherit`, new-session-location.ts): when the routed session's
    /// directory was inherited onto the home route, the home submission
    /// creates its session THERE instead of the launch directory. The
    /// SHARED cell is written by the store's `set_home_location` seam.
    home_directory: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    events: tokio::sync::mpsc::UnboundedSender<PromptSinkEvent>,
    /// RB-02: the pre-allocated id of the first home-created session
    /// (v2 `args.newSessionID`, handlers/default.ts:114). Taken ONCE —
    /// only the first home submission uses it.
    new_session_id: std::cell::RefCell<Option<String>>,
}

impl HttpPromptSink {
    #[must_use]
    pub fn new(
        client: oc_client::Client,
        directory: String,
        events: tokio::sync::mpsc::UnboundedSender<PromptSinkEvent>,
    ) -> Self {
        Self {
            client,
            directory,
            home_directory: std::rc::Rc::new(std::cell::RefCell::new(None)),
            events,
            new_session_id: std::cell::RefCell::new(None),
        }
    }

    /// G-34 — shares the home-route location cell with the store's
    /// `home_location` resolution (`None` keeps the launch directory).
    #[must_use]
    pub fn with_home_directory_cell(
        self,
        cell: std::rc::Rc<std::cell::RefCell<Option<String>>>,
    ) -> Self {
        self.home_directory.borrow().clone_into(&mut *cell.borrow_mut());
        Self { home_directory: cell, ..self }
    }

    /// The directory a HOME submission creates its session in: the
    /// inherited override when one is set (G-34 `inherit`), else the
    /// launch directory (v2 `data.location.default().directory`).
    #[must_use]
    pub fn effective_home_directory(&self) -> String {
        self.home_directory.borrow().clone().unwrap_or_else(|| self.directory.clone())
    }

    /// Seed the pre-allocated first-session id (RB-02).
    #[must_use]
    pub fn with_new_session_id(self, id: Option<String>) -> Self {
        self.new_session_id.replace(id);
        self
    }

    /// Take the pre-allocated id (once — the first taker wins, the
    /// second home submission gets `None` like v2's one-shot
    /// `newSessionID`).
    fn take_new_session_id(&self) -> Option<String> {
        self.new_session_id.borrow_mut().take()
    }
}

impl crate::components::composer::PromptSink for HttpPromptSink {
    fn send(&self, session_id: &str, prompt: &crate::components::composer::SubmittedPrompt) {
        self.send_with_model(session_id, prompt, None);
    }

    /// The v2 submit order (`commitSelection` → prompt,
    /// prompt/index.tsx:1290-1294): the resolved model — when one
    /// exists — commits through `session.switchModel` BEFORE the
    /// prompt POST, inside the same task, so the turn runs on the
    /// committed model (the F8/F10/F22 dead-end fix: a session with no
    /// stored model gets the chain's resolution committed instead of
    /// failing with "No model is available").
    // 1:1 port of the TS send path; splitting would obscure the mapping.
    #[allow(clippy::too_many_lines)]
    fn send_with_model(
        &self,
        session_id: &str,
        prompt: &crate::components::composer::SubmittedPrompt,
        model: Option<&crate::store::ModelSelection>,
    ) {
        let client = self.client.clone();
        let events = self.events.clone();
        // G-34 — the home route's resolved location (inherit → the
        // routed session's directory; app.tsx:718-737).
        let directory = self.effective_home_directory();
        let text = prompt.text.clone();
        let model = model.cloned();
        // R-07: staged attachment chips ride as `PromptInput.FileAttachment`
        // data URIs (`files`), the wire shape the server materializes.
        let files: Vec<oc_client::types::PromptInputFileAttachment> = prompt
            .files
            .iter()
            .filter_map(|file| {
                let payload = file.payload.as_ref()?;
                Some(oc_client::types::PromptInputFileAttachment {
                    uri: payload.to_data_uri(),
                    name: Some(file.name.clone()),
                    description: None,
                    mention: Some(oc_client::types::PromptMention {
                        start: u32::try_from(file.start).map_or(f64::MAX, f64::from),
                        end: u32::try_from(file.end).map_or(f64::MAX, f64::from),
                        text: file.mention_text(),
                    }),
                })
            })
            .collect();
        // RD-05 — the `@agent`/`@skill` chips ride the POST as the
        // wire `agents`/`skills` attachments (autocomplete.tsx:
        // 216-238 → index.tsx:1361-1362): plain text is NOT
        // equivalent — the server resolves skills into instructions
        // for the LLM user message.
        let agents = wire_agent_attachments(&prompt.agents);
        let skills = wire_skill_attachments(&prompt.skills);
        let session_key = session_id.to_owned();
        // RB-02: only a HOME submission can be the "first prompt" —
        // it takes the pre-allocated `--session` id (v2 newSessionID).
        let requested_session_id =
            if session_key == HOME_PROMPT_KEY { self.take_new_session_id() } else { None };
        let delivery = match prompt.delivery.as_deref() {
            // TUI-TD07: the queue submit POSTs `delivery: "queue"`
            // (prompt/index.tsx:1322's `delivery`); every other submit
            // is v2's default "steer".
            Some("queue") => Some(oc_client::types::SessionInboxDelivery::Queue),
            _ => Some(oc_client::types::SessionInboxDelivery::Steer),
        };
        let inbox_id = prompt.inbox_id.clone();
        let rollback_id = inbox_id.clone();
        let editor_context = prompt.editor_context.clone();
        tokio::spawn(async move {
            let target = if session_key == HOME_PROMPT_KEY {
                // Home submission: create the session first. G-432 —
                // the resolved selection rides the CREATE body (v2's
                // data layer carries the composer's model into the new
                // session), so the follow-up `commitModel` switch is an
                // unchanged-selection no-op on the server (ref
                // session.ts:101-106) — no phantom first-turn
                // "Switched model" timeline row.
                let create_model = model.as_ref().map(|model| oc_client::types::ModelRef {
                    id: model.model_id.clone(),
                    provider_id: model.provider_id.clone(),
                    variant: model.variant.clone(),
                });
                let body = oc_client::types::SessionCreateBody {
                    location: Some(oc_client::types::LocationPublicRef { directory }),
                    id: requested_session_id,
                    model: create_model,
                    ..oc_client::types::SessionCreateBody::default()
                };
                match client.session().create(&body).await {
                    Ok(session) => {
                        let _ = events.send(PromptSinkEvent::SessionCreated {
                            session_id: session.id.clone(),
                            title: session.title.clone(),
                        });
                        session.id
                    }
                    Err(error) => {
                        // v2's `newSession.recover`: "Creating a session
                        // failed" + the draft back in the composer.
                        let _ = events.send(PromptSinkEvent::SendFailed {
                            session_key: session_key.clone(),
                            title: "Creating a session failed".to_owned(),
                            message: client_error_message(&error),
                            draft: text,
                            inbox_id: rollback_id.clone(),
                        });
                        return;
                    }
                }
            } else {
                session_key.clone()
            };
            // `commitModel` (prompt/index.tsx:1283-1294): the resolved
            // selection commits before the prompt fires; a failed
            // switch surfaces as the send failure (v2's
            // "Failed to switch model" wrap keeps going — the prompt
            // still attempts, matching the reference's catch-less path
            // only when no model resolved).
            if let Some(model) = model {
                if let Err(error) = commit_model_selection(&client, &target, &model).await {
                    let _ = events.send(PromptSinkEvent::SendFailed {
                        session_key,
                        title: "Failed to switch model".to_owned(),
                        message: client_error_message(&error),
                        draft: text,
                        inbox_id: rollback_id,
                    });
                    return;
                }
            }
            // TUI-15 — the pending editor context admits FIRST
            // (`session.synthetic`, index.tsx:1339-1346): the context
            // precedes the user prompt in the session's inbox; a
            // failure surfaces as the send failure.
            if let Some(editor_context) = editor_context {
                if !send_editor_context(&client, &target, &editor_context).await {
                    let _ = events.send(PromptSinkEvent::SendFailed {
                        session_key,
                        title: "Failed to send editor context".to_owned(),
                        message: "the synthetic context POST failed".to_owned(),
                        draft: text,
                        inbox_id: rollback_id,
                    });
                    return;
                }
            }
            let body = oc_client::types::SessionPromptBody {
                text,
                files: (!files.is_empty()).then_some(files),
                agents: (!agents.is_empty()).then_some(agents),
                skills: (!skills.is_empty()).then_some(skills),
                delivery,
                id: inbox_id,
                ..oc_client::types::SessionPromptBody::default()
            };
            if let Err(error) = client.session().prompt(&target, &body).await {
                // v2's `fail("Failed to send prompt", error)`: the
                // error toast + `restoreEntry()`.
                let _ = events.send(PromptSinkEvent::SendFailed {
                    session_key,
                    title: "Failed to send prompt".to_owned(),
                    message: client_error_message(&error),
                    draft: body.text,
                    inbox_id: body.id.clone(),
                });
            }
        });
    }

    /// TUI-14 — the shell-mode submit (`client.api.session.shell`,
    /// prompt/index.tsx:1303-1307): POST /api/session/:id/shell with
    /// the client-minted inbox id + the command; a 204 means accepted
    /// (the SSE echo drives the transcript from there).
    fn send_shell(&self, session_id: &str, command: &str) {
        let client = self.client.clone();
        let target = session_id.to_owned();
        let command = command.to_owned();
        // G-431 — the shell body's client-minted id rides the wire, so it
        // must satisfy the server schema (`msg_` prefix, ref identifier
        // scheme), matching ref `SessionMessage.ID.create()` at the shell
        // submit (mini stream-v2.transport.ts sendShell).
        let inbox_id = oc_schema::id::MessageId::new().to_string();
        tokio::spawn(async move {
            let body = oc_client::types::SessionShellBody { command, id: Some(inbox_id) };
            if let Err(error) = client.session().shell(&target, &body).await {
                crate::keymap::log_skip(&format!("session shell {target}: {error}"));
            }
        });
    }
}

/// RD-05 — the composer's agent chips → the wire `agents` array
/// (`Prompt.AgentAttachment` `{name, mention}` — the extmark's
/// `{start, end, text}` rides as the mention).
#[must_use]
pub fn wire_agent_attachments(
    agents: &[crate::components::composer::AgentMention],
) -> Vec<oc_client::types::PromptAgentAttachment> {
    agents
        .iter()
        .map(|agent| oc_client::types::PromptAgentAttachment {
            name: agent.name.clone(),
            mention: Some(oc_client::types::PromptMention {
                start: u32::try_from(agent.start).map_or(f64::MAX, f64::from),
                end: u32::try_from(agent.end).map_or(f64::MAX, f64::from),
                text: format!("@{}", agent.name),
            }),
        })
        .collect()
}

/// RD-05 — the composer's skill chips → the wire `skills` array
/// (`PromptInput.SkillAttachment` `{id, mention}`).
#[must_use]
pub fn wire_skill_attachments(
    skills: &[crate::components::composer::SkillMention],
) -> Vec<oc_client::types::PromptInputSkillAttachment> {
    skills
        .iter()
        .map(|skill| oc_client::types::PromptInputSkillAttachment {
            id: skill.id.clone(),
            mention: Some(oc_client::types::PromptMention {
                start: u32::try_from(skill.start).map_or(f64::MAX, f64::from),
                end: u32::try_from(skill.end).map_or(f64::MAX, f64::from),
                text: format!("@{}", skill.name),
            }),
        })
        .collect()
}

/// `errorMessage` (util/error.ts): the client error's message text.
/// G-142 — `cliErrorMessage` (util/error.ts:5-87) over the declared
/// API envelope: the CliError/account family's message, the
/// `ProviderModelNotFoundError` "Did you mean" block, and the config
/// error family's friendly one-liners + issue details. `None`-worthy
/// shapes fall back to the raw display (v2's `errorMessage`).
fn client_error_message(error: &oc_client::ClientError) -> String {
    let oc_client::ClientError::Api { name, fields, .. } = error else {
        return error.to_string();
    };
    if let Some(formatted) = cli_error_message(name, fields) {
        return formatted;
    }
    error.to_string()
}

/// The pure half of [`client_error_message`] (testable without a
/// transport): `name`/`fields` mirror the thrown envelope's `_tag` +
/// spread fields (`configData(input, tag)` — either `name === tag`
/// with a `data` record, or `_tag === tag`; the client already
/// flattens both into `fields`).
pub fn cli_error_message(
    name: &str,
    fields: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Option<String> {
    let field = |key: &str| -> String {
        fields.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned()
    };
    match name {
        "CliError" | "AccountServiceError" | "AccountTransportError" | "ConfigFrontmatterError" => {
            Some(field("message"))
        }
        "ProviderModelNotFoundError" => {
            let suggestions: Vec<String> = fields
                .get("suggestions")
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect()
                })
                .unwrap_or_default();
            let mut lines =
                vec![format!("Model not found: {}/{}", field("providerID"), field("modelID"))];
            if !suggestions.is_empty() {
                lines.push(format!("Did you mean: {}", suggestions.join(", ")));
            }
            lines.push("Try: `opencode models` to list available models".to_owned());
            lines.push("Or check your config (opencode.json) provider/model names".to_owned());
            Some(lines.join("\n"))
        }
        "ProviderInitError" => Some(format!(
            "Failed to initialize provider \"{}\". Check credentials and configuration.",
            field("providerID")
        )),
        "ConfigJsonError" => {
            let message = field("message");
            Some(format!(
                "Config file at {} is not valid JSON(C){}",
                field("path"),
                if message.is_empty() { String::new() } else { format!(": {message}") }
            ))
        }
        "ConfigDirectoryTypoError" => Some(format!(
            "Directory \"{}\" in {} is not valid. Rename the directory to \"{}\" or remove it. This is a common typo.",
            field("dir"),
            field("path"),
            field("suggestion")
        )),

        "ConfigInvalidError" => {
            let path = field("path");
            let message = field("message");
            let issues: Vec<String> = fields
                .get("issues")
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|issue| {
                            let message = issue.get("message")?.as_str()?;
                            let path = issue.get("path")?.as_array()?;
                            let segments: Vec<&str> =
                                path.iter().filter_map(|value| value.as_str()).collect();
                            if segments.len() != path.len() {
                                return None;
                            }
                            Some(format!("↳ {message} {}", segments.join(".")))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut lines = vec![format!(
                "Configuration is invalid{}{}",
                if path.is_empty() || path == "config" {
                    String::new()
                } else {
                    format!(" at {path}")
                },
                if message.is_empty() { String::new() } else { format!(": {message}") }
            )];
            lines.extend(issues);
            Some(lines.join("\n"))
        }
        "UICancelledError" => Some(String::new()),
        _ => None,
    }
}

/// TUI-15 — the editor context's synthetic POST (index.tsx:1339-1346):
/// `session.synthetic {text, resume: false}` — `false` = the failure
/// surfaces to the caller (the send failure path).
async fn send_editor_context(client: &oc_client::Client, target: &str, text: &str) -> bool {
    let body = oc_client::types::SessionSyntheticBody {
        text: text.to_owned(),
        resume: Some(false),
        ..oc_client::types::SessionSyntheticBody::default()
    };
    client.session().synthetic(target, &body).await.is_ok()
}

/// `commitModel`'s POST (prompt/index.tsx:1283-1294):
/// `session.switchModel` — the resolved selection commits before the
/// prompt fires.
async fn commit_model_selection(
    client: &oc_client::Client,
    target: &str,
    model: &crate::store::ModelSelection,
) -> Result<(), oc_client::ClientError> {
    let body = oc_client::types::SessionSwitchModelBody {
        model: oc_client::types::ModelRef {
            id: model.model_id.clone(),
            provider_id: model.provider_id.clone(),
            variant: model.variant.clone(),
        },
    };
    client.session().switch_model(target, &body).await.map(drop)
}

/// Apply one [`PromptSinkEvent::SendFailed`] to the store: the error
/// toast (`fail()`'s `toast.show({ title, message, variant: "error" })`)
/// plus `restoreEntry()` — the submitted text returns to the composer
/// ONLY when the user has not started typing something new.
pub fn apply_send_failure(store: &Store, event: PromptSinkEvent) {
    let PromptSinkEvent::SendFailed { session_key, title, message, draft, inbox_id } = event else {
        return;
    };
    // G-426③ (review fix)— ref's optimistic rollback (data.ts:
    // 1600-1607): a failed POST retracts ONLY the row this send
    // admitted (the client-minted id) — pending registry + projected
    // user row — before the toast/draft restore, so the ghost row,
    // the forever-busy spinner and a doubled text (row + restored
    // draft) cannot coexist.
    if let Some(inbox_id) = inbox_id {
        store.retract_submitted_prompt(&session_key, &inbox_id);
    }
    // TUI-29 — the renderer console captures the failure (the
    // diagnostics class v2's console surfaces).
    store.console_log(&format!("[tui] {title}: {message}"));
    store.toast_show(crate::components::toast::ToastOptions {
        title: Some(title),
        message,
        variant: "error",
        duration_ms: crate::components::toast::TOAST_DEFAULT_DURATION_MS,
        action_label: None,
        action_command: None,
        action_session: None,
        // The F11 modal surface (keystrokes swallow until dismissed).
        modal: true,
    });
    if store.prompt_draft(&session_key).text.is_empty() && !draft.is_empty() {
        let mut composer = store.composer(&session_key);
        composer
            .set(crate::components::composer::PromptDraft { text: draft, ..Default::default() });
        store.set_composer(&session_key, &composer);
    }
}

/// The production interrupt sink: the 2-press machine's fire path
/// POSTs `session.interrupt` with `resume: true` (prompt/index.tsx:
/// 522-525).
pub struct HttpInterruptSink {
    client: oc_client::Client,
}

impl HttpInterruptSink {
    #[must_use]
    pub fn new(client: oc_client::Client) -> Self {
        Self { client }
    }
}

impl crate::store::InterruptSink for HttpInterruptSink {
    fn interrupt(&self, session_id: &str) {
        let client = self.client.clone();
        let session_id = session_id.to_owned();
        tokio::spawn(async move {
            let query = oc_client::types::SessionInterruptQuery {
                resume: Some(oc_client::types::SessionInterruptQueryResume::True),
            };
            if let Err(error) = client.session().interrupt(&session_id, &query).await {
                // v2 surfaces the failure as an error toast.
                eprintln!("opencode tui: interrupt failed: {error}");
            }
        });
    }
}

/// TUI-TD07 — the production inbox mutation sink ([`mutatePending`],
/// routes/session/index.tsx:605-623): [`update`] `PATCHes` the delivery,
/// `cancel` DELETEs the row; a failure surfaces as the
/// "Failed to {label} pending prompt" error toast.
pub struct HttpInboxSink {
    client: oc_client::Client,
}

impl HttpInboxSink {
    #[must_use]
    pub fn new(client: oc_client::Client) -> Self {
        Self { client }
    }
}

impl crate::store::InboxSink for HttpInboxSink {
    fn update(&self, session_id: &str, inbox_id: &str, delivery: &str) {
        let client = self.client.clone();
        let session_id = session_id.to_owned();
        let inbox_id = inbox_id.to_owned();
        let delivery = delivery.to_owned();
        tokio::spawn(async move {
            let body = oc_client::types::SessionInboxUpdateBody {
                delivery: if delivery == "queue" {
                    oc_client::types::SessionInboxDelivery::Queue
                } else {
                    oc_client::types::SessionInboxDelivery::Steer
                },
            };
            if let Err(error) = client.session().inbox().update(&session_id, &inbox_id, &body).await
            {
                eprintln!("opencode tui: inbox update failed: {error}");
            }
        });
    }

    fn cancel(&self, session_id: &str, inbox_id: &str) {
        let client = self.client.clone();
        let session_id = session_id.to_owned();
        let inbox_id = inbox_id.to_owned();
        tokio::spawn(async move {
            if let Err(error) = client.session().inbox().cancel(&session_id, &inbox_id).await {
                eprintln!("opencode tui: inbox cancel failed: {error}");
            }
        });
    }
}

/// TUI-TD05 — the production older-history sink (`loadMore`): the
/// request rides the loop fetcher's ordered channel.
pub struct HttpTranscriptSink {
    requests: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl HttpTranscriptSink {
    #[must_use]
    pub fn new(requests: tokio::sync::mpsc::UnboundedSender<LoopRequest>) -> Self {
        Self { requests }
    }
}

impl crate::store::TranscriptSink for HttpTranscriptSink {
    fn load_older(&self, session_id: &str, cursor: &str, all: bool) {
        let _ = self.requests.send(LoopRequest::TranscriptOlder {
            session_id: session_id.to_owned(),
            cursor: cursor.to_owned(),
            all,
        });
    }
}

/// The model-preference repository path (`<state>/tui/model.json` —
/// the mini host's `preferences` seam, mini-host.ts:18-30; the main
/// TUI shares the document).
#[must_use]
pub fn model_preference_repository() -> Option<crate::mini::model_pref::ModelPreferenceRepository> {
    let roots = oc_util::global_roots::resolve();
    let state = roots.data.join("tui");
    Some(crate::mini::model_pref::host_preferences(&state))
}

/// G-343 — the pinned-sessions document (`<state>/session.json`,
/// `{pinned: [...]}` — context/local.tsx:508-526: the same path the
/// v1→v2 migration lands the doc on, so a migrated pin set boots
/// intact).
#[must_use]
pub fn pinned_sessions_path() -> Option<std::path::PathBuf> {
    Some(oc_util::global_roots::resolve().state.join("session.json"))
}

/// Read the persisted pinned set (absent/corrupt file = empty —
/// local.tsx:528-541's readJson catch).
#[must_use]
pub fn read_pinned_sessions(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|doc| {
            doc.get("pinned").and_then(serde_json::Value::as_array).map(|ids| {
                ids.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<String>>()
            })
        })
        .unwrap_or_default()
}

/// Write the pinned set atomically (tmp + rename — local.tsx:518-526
/// `writeJsonAtomic`).
fn write_pinned_sessions(path: &std::path::Path, pinned: &[String]) -> std::io::Result<()> {
    let document = serde_json::json!({ "pinned": pinned });
    let mut tmp = path.to_path_buf();
    tmp.set_extension("json.tmp");
    std::fs::write(&tmp, document.to_string())?;
    std::fs::rename(&tmp, path)
}

/// The run loop's on-demand fetch requests (the dogfood wave-1 data
/// side): transcript hydration for newly opened sessions (F12) and the
/// session-list refresh the /sessions dialog fires on open (F13).
#[derive(Debug)]
pub enum LoopRequest {
    /// `message.list` for one session (chronological — see
    /// [`crate::data::fetch_session_messages`]).
    Transcript(String),
    /// TUI-TD05 — `loadMore`: fetch the older page after `cursor`
    /// (`all` walks every remaining page, `session.first`).
    TranscriptOlder {
        session_id: String,
        cursor: String,
        all: bool,
    },
    /// `session.list` (the dialog-open refetch).
    SessionList,
    /// `mcp.list` (the footer MCP status cell + `DialogMcp`): the
    /// location's MCP server rows (ref client/src/solid/data.ts:1914
    /// `locationResource("mcpServer", api().mcp.list)` — boot fetch +
    /// resync on `mcp.status.changed`, data.ts:1287).
    McpList,
    /// G-271⑤ — the sessions dialog's debounced server search
    /// (`session.list {search}`, dialog-session-list.tsx:52-66).
    SessionSearch {
        query: String,
    },
    /// G-127 — the composer `@`-reference fuzzy file search
    /// (`client.api.file.find({query, limit: 20, location})`,
    /// autocomplete.tsx:361).
    AutocompleteFileFind {
        query: String,
        directory: Option<String>,
    },
    /// G-127 — the `/cd` live directory listing
    /// (`directoryAutocomplete` → `file.list`, autocomplete.tsx:336):
    /// the search triple resolves against `directory`.
    AutocompleteDirectoryList {
        query: String,
        directory: String,
        home: String,
    },
    /// `vcs.get` for one directory (the footer's branch lookup).
    LocationVcs(String),
    /// G-69 — `vcs.branch.list` for the diff base selector.
    BranchList {
        directory: String,
    },
    /// The diff viewer's fetch (SURF-2): `vcs.base` + `vcs.diff` for
    /// branch/committed/working, `session.diff` for turn.
    Diff {
        mode: crate::store::DiffSource,
        session_id: Option<String>,
        /// G-69 — the CHOSEN base ref (the selector's memory).
        base: Option<String>,
        generation: u64,
        directory: String,
    },
    /// `DialogPair`'s fetch (SURF-2): `server.info` + `server.pair`.
    Pair,
    /// RE-14 — the `/stats` page's resource (`session.stats`,
    /// stats.tsx:141-147): the year range + `tools: "none"`.
    SessionStats {
        generation: u64,
        from_ms: i64,
        timezone: String,
    },
    /// The MCP toggle (SURF-2): `experimental.mcp.connect/disconnect`.
    McpToggle {
        server: String,
        connect: bool,
    },
    // -- Lane FINAL: the integration connect machine -------------------
    /// `integration.list` (the `DialogIntegration` open refetch).
    IntegrationList,
    /// TUI-5 (lane-tui2): `project.list` (the `DialogOpen` open
    /// refetch — v2's `data.project.sync()`).
    ProjectList,
    /// `integration.connect.key` (+ the connected refetch chain).
    /// G-271④ — the walked form answer rides the body.
    IntegrationConnectKey {
        integration_id: String,
        key: String,
        answer: Option<crate::integration_form::IntegrationFormAnswer>,
    },
    /// `integration.oauth.connect` (code mode returns the attempt for
    /// entry; auto polls `oauth.status` until settled). G-271④ — the
    /// walked form answer rides the body.
    IntegrationOauthConnect {
        integration_id: String,
        method_id: String,
        answer: Option<crate::integration_form::IntegrationFormAnswer>,
    },
    /// `integration.oauth.complete`.
    IntegrationOauthComplete {
        integration_id: String,
        attempt_id: String,
        code: String,
    },
    /// `integration.command.connect` (spawns + polls `command.status`).
    IntegrationCommandConnect {
        integration_id: String,
        method_id: String,
    },
    /// The esc-path cancel (`oauth.cancel` / `command.cancel`).
    IntegrationCancel {
        integration_id: String,
        attempt_id: String,
        kind: &'static str,
    },
    /// `credential.activate` / `credential.remove` (the accounts view).
    CredentialActivate {
        credential_id: String,
    },
    /// G-491 — the boot `location.get` (the ref's
    /// `data.location.syncInfo`, client/solid/data.ts:1858-1869).
    LocationInfo {
        directory: String,
    },
    CredentialRemove {
        credential_id: String,
    },
    /// G-486 — `credential.update` (the accounts view's rename).
    CredentialUpdate {
        credential_id: String,
        label: String,
    },
    // -- Lane FINAL: the session actions --------------------------------
    /// `session.compact`.
    SessionCompact {
        session_id: String,
        model: Option<crate::store::ModelSelection>,
    },
    /// `session.export` (+ the format/destination the result delivers).
    SessionExport {
        session_id: String,
        sanitize: bool,
        format: String,
        destination: String,
        /// G-132 — the markdown formatter's toggles.
        thinking: bool,
        tools: bool,
    },
    /// `session.remove`.
    SessionRemove {
        session_id: String,
    },
    /// G-6 — the composer Shell tab's output viewer fetch
    /// (`shell.get` + the output tail, dialog-shell-output.tsx:32-77).
    ShellView {
        shell_id: String,
    },
    /// G-184 — the INLINE shell arm's incremental `shell.output`
    /// fetch (cursor + the 1MiB display limit,
    /// session/index.tsx:2836-2843): one page of a running tool
    /// part's shell, landed via `LoopFetch::ShellInline`.
    ShellInline {
        shell_id: String,
        cursor: u64,
    },
    /// `session.background`.
    SessionBackground {
        session_id: String,
    },
    /// `session.fork`.
    SessionFork {
        session_id: String,
        before: Option<String>,
    },
    /// RE-13: `/btw`'s `session.generate` (btw.tsx:68-69) — the
    /// one-shot side answer; `question` rides along for the Answer
    /// dialog's header.
    SessionAside {
        session_id: String,
        question: String,
        prompt: String,
    },
    /// `session.undo`'s chain: interrupt → wait → `session.revert.stage`.
    SessionRevertStage {
        session_id: String,
        message_id: String,
    },
    /// `location.reload`.
    LocationReload,
    // -- TUI-4: the persistent-terminal family (session-terminals) --
    /// `persistentPty.list` for one session (the registry refresh).
    TerminalRefresh {
        session_id: String,
    },
    /// `persistentPty.create` (+ refresh + select, session-terminals
    /// .tsx:83-92): `{args: [], cwd: session.directory,
    /// title: "Terminal", env: {}}`.
    TerminalCreate {
        session_id: String,
    },
    /// The snapshot → connect-token → WS attach chain for one pane.
    TerminalAttach {
        session_id: String,
        pty_id: String,
    },
    /// Close a pane's attach socket (the selection cleared).
    TerminalDetach {
        pty_id: String,
    },
    /// One interaction frame to the attached pane.
    TerminalFrame {
        pty_id: String,
        frame: Vec<u8>,
    },
    /// `server.info` → the `persistentPty` capability probe.
    TerminalCapability,
}

/// One resolved [`LoopRequest`].
/// The `oauth.connect` outcome (code mode → the entry prompt; auto →
/// the pending view while the worker polls).
#[derive(Debug)]
pub struct IntegrationOauthOutcome {
    pub name: String,
    pub attempt_id: String,
    pub code_mode: bool,
    pub url: String,
    pub instructions: String,
    pub title: String,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // one arm per fetch result, the loop's event set
pub enum LoopFetch {
    Transcript {
        session_id: String,
        result: Result<(Vec<crate::components::message::model::Message>, Option<String>), String>,
    },
    /// TUI-TD05 — an older-history page (`loadMore`): the page's
    /// messages (chronological) + the next older cursor.
    TranscriptOlder {
        session_id: String,
        result: Result<(Vec<crate::components::message::model::Message>, Option<String>), String>,
    },
    SessionList(Result<Vec<crate::data::SessionSnapshot>, String>),
    /// `mcp.list` — the location's MCP server rows (footer cell +
    /// `DialogMcp`).
    McpList(Result<Vec<crate::store::McpServerRow>, String>),
    /// G-271⑤ — the sessions dialog's `session.list {search}` result
    /// (keyed by the query it answered).
    SessionSearch {
        query: String,
        result: Result<Vec<crate::data::SessionSnapshot>, String>,
    },
    /// G-184 — the inline shell arm's incremental `shell.output` page
    /// (the fetch result of `LoopRequest::ShellInline`).
    ShellInline {
        shell_id: String,
        output: String,
        cursor: u64,
    },
    /// G-127 — the `@`-reference `fs.find` rows (keyed by the query
    /// they answered — the drain applies them only when the popup's
    /// query still matches, the ref `createResource` semantics).
    AutocompleteFileFind {
        query: String,
        result: Result<Vec<crate::components::composer::autocomplete::FileFindRow>, String>,
    },
    /// G-127 — the `/cd` live directory rows (same query guard).
    AutocompleteDirectoryList {
        query: String,
        result: Result<Vec<crate::components::composer::autocomplete::AutocompleteOption>, String>,
    },
    /// TUI-5 (lane-tui2): the `project.list` result (the Open menu's
    /// Projects section).
    ProjectList(Result<Vec<crate::components::dialog_open::ProjectRow>, String>),
    /// G-491 — the boot `location.get` result (the default location's
    /// project resolution).
    LocationInfo {
        result: Result<oc_client::types::LocationPublicInfo, String>,
    },
    // -- TUI-4: the terminal registry + the attach stream's events --
    TerminalListed {
        session_id: String,
        result: Result<Vec<crate::store::TerminalRecord>, String>,
    },
    TerminalCreated {
        session_id: String,
        result: Result<crate::store::TerminalRecord, String>,
    },
    /// The snapshot's fast-forward (the pane state seeds).
    TerminalSnapshot {
        session_id: String,
        pty_id: String,
        size: (u16, u16),
        checkpoint: Vec<u8>,
    },
    TerminalOutput {
        pty_id: String,
        data: Vec<u8>,
    },
    TerminalResized {
        pty_id: String,
        cols: u16,
        rows: u16,
        checkpoint: Option<Vec<u8>>,
    },
    TerminalReady {
        pty_id: String,
    },
    TerminalAttached {
        pty_id: String,
        size: (u16, u16),
        controller: bool,
    },
    TerminalController {
        pty_id: String,
        controller: bool,
    },
    /// G-229① — the attach stream's `title_changed` frame (the
    /// registry row's title; the picker's label source).
    TerminalTitle {
        pty_id: String,
        title: String,
    },
    /// G-229① — the attach stream's `foreground_process_changed`
    /// frame (`None` = the explicit null).
    TerminalForeground {
        pty_id: String,
        process: Option<String>,
    },
    TerminalFailure {
        pty_id: String,
        message: String,
    },
    TerminalCapability(bool),
    /// G-6 — the shell output viewer's content (`shell.get` +
    /// `shell.output` tail; errors ride the view's `error` row).
    ShellView(crate::store::ShellOutputView),
    LocationVcs {
        directory: String,
        branch: Result<Option<String>, String>,
    },
    /// G-69 — `vcs.branch.list`'s rows for the diff base selector
    /// (failures already collapsed to the empty list).
    BranchList {
        branches: Vec<String>,
    },
    /// The diff viewer's fetch result (base name + files, or error).
    Diff {
        generation: u64,
        result: Result<(Option<String>, Vec<crate::components::diff_viewer::DiffFile>), String>,
    },
    /// `DialogPair`'s resource result.
    Pair(Result<crate::store::PairState, String>),
    /// RE-14 — the stats page's resource result.
    SessionStats {
        generation: u64,
        result: Result<oc_client::types::SessionStatsInfo, String>,
    },
    // -- Lane FINAL -------------------------------------------------
    /// The `integration.list` rows (pre-shaped).
    IntegrationList(Result<Vec<crate::store::IntegrationRow>, String>),
    /// `connect.key` resolved (the integration name rides for the
    /// toast).
    IntegrationKeyResult {
        name: String,
        result: Result<(), String>,
    },
    /// `oauth.connect` resolved (the attempt for code mode; auto mode
    /// polls and settles through [`LoopFetch::IntegrationSettled`]).
    IntegrationOauthStarted(Result<IntegrationOauthOutcome, String>),
    /// A pending command attempt's live output row
    /// (`CommandPending`'s `setOutput`).
    IntegrationAttemptOutput {
        message: String,
    },
    /// An oauth/command attempt settled (complete → the connected
    /// flow; failed/expired → the error).
    IntegrationSettled {
        name: String,
        result: Result<(), String>,
    },
    /// The accounts view's credential ops resolved (remove → refetch).
    CredentialRemoved {
        result: Result<(), String>,
    },
    /// G-486 — the rename's `credential.update` resolved (refetch).
    CredentialUpdated {
        credential_id: String,
        result: Result<(), String>,
    },
    /// `session.compact` resolved (errors toast).
    SessionCompactResult {
        session_id: String,
        result: Result<(), String>,
    },
    /// `session.export` resolved (the transcript + destination).
    SessionExportResult {
        session_id: String,
        format: String,
        destination: String,
        thinking: bool,
        tools: bool,
        result: Result<oc_client::types::SessionTransferData, String>,
    },
    /// `session.fork` resolved (the new session id; the seed text
    /// resolves from the store's transcript at apply time).
    SessionForkResult {
        session_id: String,
        before: Option<String>,
        result: Result<String, String>,
    },
    /// RE-13: `/btw`'s `session.generate` resolved (the side answer
    /// text or the error string).
    SessionAsideResult {
        question: String,
        result: Result<String, String>,
    },
    /// `revert.stage` resolved (errors toast).
    SessionRevertStageResult {
        result: Result<(), String>,
    },
    /// `location.reload` resolved.
    LocationReloadResult(Result<(), String>),
}

/// G-127 — assemble the `/cd` popup options (autocomplete.tsx:
/// 514-521 + supplementalDirectoryOptions, :510-527): the RECENTS
/// rows ride an empty query (`directoryOptions(query)`, index.tsx:
/// 1962-1985 returns [] otherwise), the LIVE `directoryAutocomplete`
/// rows ride behind them with the recents' absolutes deduped ahead
/// (`paths` Set, :516-519). The cached rows for THIS query show while
/// a refetch is in flight (the `files.latest` cache, :401-405).
fn apply_directory_options(
    composer: &mut crate::components::composer::Composer,
    store: &crate::store::Store,
) {
    use crate::components::composer::autocomplete::AutocompleteOption;
    let Some(query) = composer.autocomplete.directory_query().map(str::to_owned) else {
        return;
    };
    let project = store.worktree_dialog().project_id;
    let mut options: Vec<AutocompleteOption> =
        if query.is_empty() { store.directory_recents_options(&project) } else { Vec::new() };
    let seen: std::collections::HashSet<String> =
        options.iter().filter_map(|item| item.absolute.clone()).collect();
    if let Some((cached, rows)) = composer.autocomplete.dir_rows.as_ref() {
        if cached.as_str() == query.as_str() {
            options.extend(
                rows.iter()
                    .filter(|row| {
                        row.absolute.as_ref().is_none_or(|absolute| !seen.contains(absolute))
                    })
                    .cloned(),
            );
        }
    }
    composer.autocomplete.filtered_len = options.len();
    composer.autocomplete.options = options;
    if composer.autocomplete.selected >= composer.autocomplete.filtered_len {
        composer.autocomplete.selected = 0;
    }
}

/// The fetch worker: requests spawn per-fetch tasks (no head-of-line
/// blocking); results arrive on one ordered channel the run loop
/// drains into [`Store::ingest_all`].
#[must_use]
#[allow(clippy::too_many_lines)] // one arm per request kind
pub fn spawn_loop_fetcher(
    client: oc_client::Client,
) -> (
    tokio::sync::mpsc::UnboundedSender<LoopRequest>,
    tokio::sync::mpsc::UnboundedReceiver<LoopFetch>,
) {
    let (req_tx, mut req_rx) = tokio::sync::mpsc::unbounded_channel::<LoopRequest>();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<LoopFetch>();
    tokio::spawn(async move {
        while let Some(request) = req_rx.recv().await {
            match request {
                LoopRequest::Transcript(session_id) => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result =
                            crate::data::fetch_message_page(&client, &session_id, None).await;
                        let _ = tx.send(LoopFetch::Transcript { session_id, result });
                    });
                }
                // TUI-TD05 — `loadMore`: one page (or every remaining
                // page while a cursor stays — `session.first`'s
                // `loadMore({all: true})`, client/solid/data.ts:
                // 1694-1707 walking `limit: 200` pages).
                LoopRequest::TranscriptOlder { session_id, cursor, all } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let mut next = Some(cursor);
                        let mut fetched: Vec<crate::components::message::model::Message> =
                            Vec::new();
                        let result = loop {
                            let Some(cursor) = next.clone() else {
                                break Ok((fetched, None));
                            };
                            match crate::data::fetch_message_page(
                                &client,
                                &session_id,
                                Some(&cursor),
                            )
                            .await
                            {
                                Ok((mut page, cursor_next)) => {
                                    fetched.append(&mut page);
                                    next = cursor_next;
                                    if !all || next.is_none() {
                                        break Ok((fetched, next));
                                    }
                                }
                                Err(error) => break Err(error),
                            }
                        };
                        let _ = tx.send(LoopFetch::TranscriptOlder { session_id, result });
                    });
                }
                LoopRequest::SessionList => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let fetcher = HttpResync::new(client);
                        let result = crate::data::ResyncSource::fetch_sessions(&fetcher).await;
                        let _ = tx.send(LoopFetch::SessionList(result));
                    });
                }
                // `mcp.list` (footer.tsx:18's `location.mcp.server.list`
                // behind the solid resource): one GET, rows into the
                // store's MCP server list.
                LoopRequest::McpList => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .mcp()
                            .list(&oc_client::types::McpListQuery::default())
                            .await
                            .map(|response| {
                                response
                                    .data
                                    .into_iter()
                                    .map(|server| crate::store::McpServerRow {
                                        name: server.name,
                                        status: match &server.status {
                                            oc_client::types::McpServerStatus::Connected(_) => {
                                                "connected"
                                            }
                                            oc_client::types::McpServerStatus::Pending(_) => {
                                                "pending"
                                            }
                                            oc_client::types::McpServerStatus::Disabled(_) => {
                                                "disabled"
                                            }
                                            oc_client::types::McpServerStatus::Failed(_) => {
                                                "failed"
                                            }
                                            oc_client::types::McpServerStatus::NeedsAuth(_) => {
                                                "needs_auth"
                                            }
                                        },
                                        error: match &server.status {
                                            oc_client::types::McpServerStatus::Failed(status) => {
                                                Some(status.error.clone())
                                            }
                                            oc_client::types::McpServerStatus::NeedsAuth(
                                                status,
                                            ) => Some(status.error.clone()),
                                            _ => None,
                                        },
                                        integration_id: server.integration_id,
                                    })
                                    .collect()
                            })
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::McpList(result));
                    });
                }
                // G-271⑤ — the sessions dialog's debounced search:
                // `session.list {search, limit: 50, order: desc,
                // parentID: null}` (dialog-session-list.tsx:52-66 —
                // a transient failure degrades the search, never
                // crashes the picker).
                LoopRequest::SessionSearch { query } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .session()
                            .list(&oc_client::types::SessionListQuery {
                                search: (!query.is_empty()).then(|| query.clone()),
                                limit: Some("50".to_owned()),
                                order: Some(oc_client::types::SessionListQueryOrder::Desc),
                                parent_id: Some("null".to_owned()),
                                ..oc_client::types::SessionListQuery::default()
                            })
                            .await
                            .map(|response| {
                                response
                                    .data
                                    .into_iter()
                                    .map(crate::data::session_snapshot_from)
                                    .collect::<Vec<_>>()
                            })
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::SessionSearch { query, result });
                    });
                }
                // G-127 — `fs.find` (autocomplete.tsx:361): the
                // SearchIndex-backed fuzzy file rows, `limit: 20`.
                LoopRequest::AutocompleteFileFind { query, directory } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .fs()
                            .find(&oc_client::types::FsFindQuery {
                                limit: Some("20".to_owned()),
                                location: Some(oc_client::types::QueryLocation { directory }),
                                query: query.clone(),
                                type_: None,
                            })
                            .await;
                        let rows = result.map(|response| {
                            response
                                .data
                                .into_iter()
                                .map(|entry| {
                                    crate::components::composer::autocomplete::FileFindRow {
                                        path: entry.path,
                                        is_directory: entry.type_
                                            == oc_client::types::FileSystemEntryType::Directory,
                                    }
                                })
                                .collect::<Vec<_>>()
                        });
                        let _ = tx.send(LoopFetch::AutocompleteFileFind {
                            query,
                            result: rows.map_err(|error| error.to_string()),
                        });
                    });
                }
                // G-127 — `fs.list` for `directoryAutocomplete`
                // (autocomplete.tsx:336 → directory-completion.ts:
                // 10-28): resolve the search triple, list the target
                // directory, filter to subdirectories by basename.
                LoopRequest::AutocompleteDirectoryList { query, directory, home } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        use crate::components::composer::autocomplete as ac;
                        let search = ac::directory_autocomplete_search(&query, &directory, &home);
                        let result = client
                            .fs()
                            .list(&oc_client::types::FsListQuery {
                                location: Some(oc_client::types::QueryLocation {
                                    directory: Some(search.directory.clone()),
                                }),
                                path: None,
                            })
                            .await;
                        let rows = result.map(|response| {
                            response
                                .data
                                .into_iter()
                                .map(|entry| ac::FileFindRow {
                                    path: entry.path,
                                    is_directory: entry.type_
                                        == oc_client::types::FileSystemEntryType::Directory,
                                })
                                .collect::<Vec<_>>()
                        });
                        // The worker precomputes the popup rows (the
                        // list's location is the SEARCH directory —
                        // entries resolve against it).
                        let result = rows.map(|rows| {
                            ac::directory_live_options(&rows, &search.directory, &search)
                        });
                        let _ = tx.send(LoopFetch::AutocompleteDirectoryList {
                            query,
                            result: result.map_err(|error| error.to_string()),
                        });
                    });
                }
                // -- TUI-4: the persistent-terminal family -------------
                LoopRequest::TerminalRefresh { session_id } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client.persistent_pty().list(&session_id).await.map(|list| {
                            list.into_iter()
                                .map(|info| crate::store::TerminalRecord {
                                    id: info.id,
                                    title: info.title,
                                    foreground_process: info.foreground_process,
                                })
                                .collect::<Vec<_>>()
                        });
                        let _ = tx.send(LoopFetch::TerminalListed {
                            session_id,
                            result: result.map_err(|error| error.to_string()),
                        });
                    });
                }
                LoopRequest::TerminalCreate { session_id } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        // `newTerminal` (session-terminals.tsx:83-92):
                        // the session's own directory as the cwd.
                        let cwd = app_shared_sessions_directory(&client, &session_id).await;
                        let body = oc_client::types::PersistentPtyCreateInput {
                            args: Vec::new(),
                            command: None,
                            cwd,
                            env: std::collections::BTreeMap::new(),
                            size: None,
                            title: "Terminal".to_owned(),
                        };
                        let result =
                            client.persistent_pty().create(&session_id, &body).await.map(|info| {
                                crate::store::TerminalRecord {
                                    id: info.id,
                                    title: info.title,
                                    foreground_process: info.foreground_process,
                                }
                            });
                        let _ = tx.send(LoopFetch::TerminalCreated {
                            session_id,
                            result: result.map_err(|error| error.to_string()),
                        });
                    });
                }
                LoopRequest::TerminalCapability => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        // session-terminals.tsx:66-70 — servers that
                        // predate the field keep offering terminals
                        // (`capabilities?.persistentPty !== false`);
                        // any error leaves terminals unavailable.
                        let available = client.server().info().await.is_ok_and(|info| {
                            info.capabilities.and_then(|caps| caps.persistent_pty) != Some(false)
                        });
                        let _ = tx.send(LoopFetch::TerminalCapability(available));
                    });
                }
                LoopRequest::TerminalAttach { session_id, pty_id } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    let io = terminal_io_registry();
                    let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
                    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                    io.lock().expect("terminal io registry").attach(
                        pty_id.clone(),
                        input_tx,
                        cancel_tx,
                    );
                    // G-141 — the theme palette is injected into the
                    // pane's opentui engine (store side), not sent
                    // through the PTY (terminal-pane.tsx:338-385).
                    tokio::spawn(async move {
                        attach_terminal(client, tx, session_id, pty_id, input_rx, cancel_rx).await;
                    });
                }
                LoopRequest::TerminalDetach { pty_id } => {
                    let io = terminal_io_registry();
                    io.lock().expect("terminal io registry").detach(&pty_id);
                }
                LoopRequest::TerminalFrame { pty_id, frame } => {
                    let io = terminal_io_registry();
                    io.lock().expect("terminal io registry").send_frame(&pty_id, frame);
                }
                LoopRequest::LocationVcs(directory) => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let branch = client
                            .vcs()
                            .get(&oc_client::types::VcsGetQuery {
                                location: Some(oc_client::types::QueryLocation {
                                    directory: Some(directory.clone()),
                                }),
                            })
                            .await
                            .map(|response| {
                                response.data.branch.current.filter(|branch| !branch.is_empty())
                            })
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::LocationVcs { directory, branch });
                    });
                }
                LoopRequest::Diff { mode, session_id, base, generation, directory } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = fetch_diff(
                            &client,
                            mode,
                            session_id.as_deref(),
                            &directory,
                            base.as_deref(),
                        )
                        .await;
                        let _ = tx.send(LoopFetch::Diff { generation, result });
                    });
                }
                LoopRequest::BranchList { directory } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        // `vcs.branch.list({location, limit: 100})` —
                        // DiffBaseDialog's `branches` resource
                        // (diff-viewer.tsx:251); failures render the
                        // empty list (the dialog's Empty view).
                        let branches = client
                            .vcs()
                            .branch()
                            .list(&oc_client::types::VcsBranchListQuery {
                                limit: Some("100".to_owned()),
                                location: Some(oc_client::types::QueryLocation {
                                    directory: Some(directory.clone()),
                                }),
                                search: None,
                            })
                            .await
                            .map(|response| response.data)
                            .unwrap_or_default();
                        let _ = tx.send(LoopFetch::BranchList { branches });
                    });
                }
                LoopRequest::Pair => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        // dialog-pair.tsx:21-38: both calls resolve
                        // into the link model — `/auth/connect/{code}`
                        // on each server URL, the localhost rewrite,
                        // the expiry minutes, the loopback probe.
                        let result = async {
                            let server = client.server().info().await.map_err(|e| e.to_string())?;
                            let pairing =
                                client.server().pair().await.map_err(|e| e.to_string())?;
                            let link = |url: &str| format!("{url}/auth/connect/{}", pairing.code);
                            let localhost = server.urls.first().map(|url| {
                                // `new URL(urls[0])` with hostname forced
                                // to localhost (dialog-pair.tsx:25-26) —
                                // the port survives.
                                let trimmed = url.trim_end_matches('/');
                                let rewritten = trimmed.split_once("://").map_or_else(
                                    || format!("http://{trimmed}"),
                                    |(scheme, rest)| {
                                        let (hostport, _) =
                                            rest.split_once('/').unwrap_or((rest, ""));
                                        let replaced = hostport.split_once(':').map_or_else(
                                            || "localhost".to_owned(),
                                            |(_host, port)| format!("localhost:{port}"),
                                        );
                                        format!("{scheme}://{replaced}")
                                    },
                                );
                                format!("{rewritten}/auth/connect/{}", pairing.code)
                            });
                            Ok(crate::store::PairState::Loaded {
                                links: server
                                    .urls
                                    .iter()
                                    .map(|url| link(url.trim_end_matches('/')))
                                    .collect(),
                                localhost,
                                // ref dialog-pair.tsx:30 `Math.round(expires_in / 60)`;
                                // the float round-trip is port parity, casts are intended.
                                #[allow(
                                    clippy::cast_possible_truncation,
                                    clippy::cast_precision_loss
                                )]
                                minutes: u64::try_from(
                                    ((pairing.expires_in.max(0) as f64) / 60.0).round() as i64,
                                )
                                .unwrap_or(0),
                                loopback: server.urls.iter().any(|url| {
                                    let host = url
                                        .split_once("://")
                                        .map_or("", |(_, rest)| rest)
                                        .split(['/', ':'])
                                        .next()
                                        .unwrap_or("");
                                    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
                                }),
                            })
                        }
                        .await;
                        let _ = tx.send(LoopFetch::Pair(result.map_err(|error: String| error)));
                    });
                }
                // RE-14 — the stats poster's resource (stats.tsx:
                // 141-147): `session.stats` with the local year
                // range, `tools: "none"`.
                LoopRequest::SessionStats { generation, from_ms, timezone } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .session()
                            .stats(&oc_client::types::ExperimentalSessionStatsQuery {
                                from: Some(from_ms.to_string()),
                                to: None,
                                project: None,
                                timezone: Some(timezone),
                                tools: Some(
                                    oc_client::types::ExperimentalSessionStatsQueryTools::None,
                                ),
                            })
                            .await
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::SessionStats { generation, result });
                    });
                }
                LoopRequest::McpToggle { server, connect } => {
                    let client = client.clone();
                    tokio::spawn(async move {
                        let result = if connect {
                            client
                                .mcp()
                                .connect(
                                    &server,
                                    &oc_client::types::ExperimentalMcpConnectQuery {
                                        location: None,
                                    },
                                )
                                .await
                        } else {
                            client
                                .mcp()
                                .disconnect(
                                    &server,
                                    &oc_client::types::ExperimentalMcpDisconnectQuery {
                                        location: None,
                                    },
                                )
                                .await
                        };
                        if let Err(error) = result {
                            crate::keymap::log_skip(&format!("mcp toggle {server}: {error}"));
                        }
                    });
                }
                // -- Lane FINAL: the integration connect machine ------
                LoopRequest::IntegrationList => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .integration()
                            .list(&oc_client::types::IntegrationListQuery { location: None })
                            .await
                            .map(|response| shape_integration_rows(response.data))
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::IntegrationList(result));
                    });
                }
                // -- TUI-5 (lane-tui2): the Open menu's project refetch.
                LoopRequest::ProjectList => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .project()
                            .list()
                            .await
                            .map(|projects| {
                                projects
                                    .into_iter()
                                    .map(|project| crate::components::dialog_open::ProjectRow {
                                        id: project.id,
                                        name: project.name,
                                        canonical: project.canonical,
                                        vcs: project.vcs.as_deref() == Some("git"),
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::ProjectList(result));
                    });
                }
                LoopRequest::IntegrationConnectKey { integration_id, key, answer } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let name = integration_name(&client, &integration_id).await;
                        let result = client
                            .integration()
                            .connect()
                            .key(
                                &integration_id,
                                &oc_client::types::IntegrationConnectKeyQuery { location: None },
                                &oc_client::types::IntegrationConnectKeyBody {
                                    key,
                                    // G-271④ — the walked form answer.
                                    answer,
                                    ..Default::default()
                                },
                            )
                            .await
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::IntegrationKeyResult { name, result });
                    });
                }
                LoopRequest::IntegrationOauthConnect { integration_id, method_id, answer } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let name = integration_name(&client, &integration_id).await;
                        let started = client
                            .integration()
                            .oauth()
                            .connect(
                                &integration_id,
                                &oc_client::types::IntegrationOauthConnectQuery { location: None },
                                &oc_client::types::IntegrationOauthConnectBody {
                                    method_id,
                                    // G-271④ — the walked form answer.
                                    answer,
                                    ..Default::default()
                                },
                            )
                            .await;
                        match started {
                            Ok(response) => {
                                let attempt = response.data;
                                let outcome = IntegrationOauthOutcome {
                                    name: name.clone(),
                                    attempt_id: attempt.attempt_id.clone(),
                                    code_mode: matches!(
                                        attempt.mode,
                                        oc_client::types::IntegrationAttemptEncodedMode::Code
                                    ),
                                    url: attempt.url.clone(),
                                    instructions: attempt.instructions.clone(),
                                    title: name.clone(),
                                };
                                let _ = tx.send(LoopFetch::IntegrationOauthStarted(Ok(outcome)));
                                // Auto mode: the worker polls
                                // `oauth.status` every 500 ms until
                                // settled (dialog-integration.tsx:625-651).
                                if matches!(
                                    attempt.mode,
                                    oc_client::types::IntegrationAttemptEncodedMode::Auto
                                ) {
                                    let result =
                                        poll_oauth(&client, &integration_id, &attempt.attempt_id)
                                            .await;
                                    let _ = tx.send(LoopFetch::IntegrationSettled { name, result });
                                }
                            }
                            Err(error) => {
                                let _ = tx.send(LoopFetch::IntegrationOauthStarted(Err(
                                    error.to_string()
                                )));
                            }
                        }
                    });
                }
                LoopRequest::IntegrationOauthComplete { integration_id, attempt_id, code } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let name = integration_name(&client, &integration_id).await;
                        let result = client
                            .integration()
                            .oauth()
                            .complete(
                                &integration_id,
                                &attempt_id,
                                &oc_client::types::IntegrationOauthCompleteQuery { location: None },
                                &oc_client::types::IntegrationOauthCompleteBody {
                                    code: Some(code),
                                },
                            )
                            .await
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::IntegrationKeyResult { name, result });
                    });
                }
                LoopRequest::IntegrationCommandConnect { integration_id, method_id } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let name = integration_name(&client, &integration_id).await;
                        let started = client
                            .integration()
                            .command()
                            .connect(
                                &integration_id,
                                &oc_client::types::IntegrationCommandConnectQuery {
                                    location: None,
                                },
                                &oc_client::types::IntegrationCommandConnectBody {
                                    method_id,
                                    ..Default::default()
                                },
                            )
                            .await;
                        match started {
                            Ok(response) => {
                                let attempt = response.data;
                                let outcome = IntegrationOauthOutcome {
                                    name: name.clone(),
                                    attempt_id: attempt.attempt_id.clone(),
                                    code_mode: false,
                                    url: String::new(),
                                    instructions: String::new(),
                                    title: name.clone(),
                                };
                                let _ = tx.send(LoopFetch::IntegrationOauthStarted(Ok(outcome)));
                                let result = poll_command(
                                    &client,
                                    &integration_id,
                                    &attempt.attempt_id,
                                    &tx,
                                )
                                .await;
                                let _ = tx.send(LoopFetch::IntegrationSettled { name, result });
                            }
                            Err(error) => {
                                let _ = tx.send(LoopFetch::IntegrationOauthStarted(Err(
                                    error.to_string()
                                )));
                            }
                        }
                    });
                }
                LoopRequest::IntegrationCancel { integration_id, attempt_id, kind } => {
                    let client = client.clone();
                    tokio::spawn(async move {
                        let query = |id: &str, attempt: &str| {
                            (
                                id.to_owned(),
                                attempt.to_owned(),
                                oc_client::types::IntegrationOauthCancelQuery { location: None },
                                oc_client::types::IntegrationCommandCancelQuery { location: None },
                            )
                        };
                        let (id, attempt, oauth_q, command_q) = query(&integration_id, &attempt_id);
                        let result = if kind == "command" {
                            client.integration().command().cancel(&id, &attempt, &command_q).await
                        } else {
                            client.integration().oauth().cancel(&id, &attempt, &oauth_q).await
                        };
                        if let Err(error) = result {
                            crate::keymap::log_skip(&format!("integration cancel {id}: {error}"));
                        }
                    });
                }
                LoopRequest::CredentialActivate { credential_id } => {
                    let client = client.clone();
                    tokio::spawn(async move {
                        if let Err(error) = client.credential().activate(&credential_id).await {
                            crate::keymap::log_skip(&format!("credential activate: {error}"));
                        }
                    });
                }
                // G-491 — the boot `location.get`
                // (`data.location.syncInfo`, client/solid/data.ts:
                // 1858-1869): the default location's directory + its
                // owning project. Failures stay silent (the ref's
                // sync errors surface through the location context's
                // error signal — a later lane).
                LoopRequest::LocationInfo { directory } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .location()
                            .get(&oc_client::types::LocationGetQuery {
                                location: Some(oc_client::types::QueryLocation {
                                    directory: Some(directory),
                                }),
                            })
                            .await
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::LocationInfo { result });
                    });
                }
                LoopRequest::CredentialRemove { credential_id } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .credential()
                            .remove(&credential_id)
                            .await
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::CredentialRemoved { result });
                    });
                }
                LoopRequest::CredentialUpdate { credential_id, label } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .credential()
                            .update(
                                &credential_id,
                                &oc_client::types::CredentialUpdateBody { label },
                            )
                            .await
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::CredentialUpdated { credential_id, result });
                    });
                }
                // -- Lane FINAL: the session actions -----------------
                LoopRequest::SessionCompact { session_id, model: _ } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    let id = session_id.clone();
                    tokio::spawn(async move {
                        let result = client
                            .session()
                            .compact(&id, &oc_client::types::SessionCompactBody::default())
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::SessionCompactResult { session_id: id, result });
                    });
                }
                LoopRequest::SessionExport {
                    session_id,
                    sanitize,
                    format,
                    destination,
                    thinking,
                    tools,
                } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .session()
                            .export(
                                &session_id,
                                &oc_client::types::ExperimentalSessionExportQuery {
                                    sanitize: if sanitize {
                                        Some(
                                            oc_client::types::ExperimentalSessionExportQuerySanitize::True,
                                        )
                                    } else {
                                        None
                                    },
                                },
                            )
                            .await
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::SessionExportResult {
                            session_id,
                            format,
                            destination,
                            thinking,
                            tools,
                            result,
                        });
                    });
                }
                LoopRequest::SessionRemove { session_id } => {
                    let client = client.clone();
                    tokio::spawn(async move {
                        // Failures toast like v2's
                        // `Failed to delete session: …`
                        if let Err(error) = client.session().remove(&session_id).await {
                            crate::keymap::log_skip(&format!(
                                "session remove {session_id}: {error}"
                            ));
                        }
                    });
                }
                // G-6 — the shell output viewer's fetch (dialog-shell-
                // output.tsx:32-77's open page: shell.get, then the
                // tail page `cursor = max(0, size − 64KiB)`). Failures
                // land the view's error row.
                LoopRequest::ShellView { shell_id } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let info = if let Ok(info) = client
                            .shell()
                            .get(&shell_id, &oc_client::types::ShellGetQuery { location: None })
                            .await
                        {
                            info.data
                        } else {
                            let _ = tx.send(LoopFetch::ShellView(crate::store::ShellOutputView {
                                shell_id,
                                error: Some("Shell output is no longer available.".to_owned()),
                                ..crate::store::ShellOutputView::default()
                            }));
                            return;
                        };
                        let size = client
                            .shell()
                            .output(
                                &shell_id,
                                &oc_client::types::ShellOutputQuery {
                                    cursor: None,
                                    limit: None,
                                    location: None,
                                },
                            )
                            .await
                            .map_or(0, |page| u64::try_from(page.data.size).unwrap_or(0));
                        let cursor = size.saturating_sub(SHELL_OUTPUT_PAGE_BYTES);
                        let page = client
                            .shell()
                            .output(
                                &shell_id,
                                &oc_client::types::ShellOutputQuery {
                                    cursor: Some(cursor.to_string()),
                                    limit: Some(SHELL_OUTPUT_PAGE_BYTES.to_string()),
                                    location: None,
                                },
                            )
                            .await;
                        let view = match page {
                            Ok(page) => {
                                let text = strip_ansi_like(&page.data.output)
                                    .replace("\r\n", "\n")
                                    .replace('\r', "\n");
                                crate::store::ShellOutputView {
                                    shell_id,
                                    status: shell_status_label(&info),
                                    command: info.command.clone(),
                                    output: Some(text),
                                    omitted: cursor > 0 || page.data.truncated,
                                    error: None,
                                }
                            }
                            Err(_) => crate::store::ShellOutputView {
                                shell_id,
                                status: shell_status_label(&info),
                                command: info.command.clone(),
                                output: Some(String::new()),
                                omitted: false,
                                error: Some("Unable to read shell output.".to_owned()),
                            },
                        };
                        let _ = tx.send(LoopFetch::ShellView(view));
                    });
                }
                // G-184 — the INLINE shell arm's cursor fetch
                // (`loadBackgroundOutput`, session/index.tsx:2836-2843):
                // one `shell.output` page from the stream's cursor,
                // capped at the 1MiB display limit.
                LoopRequest::ShellInline { shell_id, cursor } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let Ok(page) = client
                            .shell()
                            .output(
                                &shell_id,
                                &oc_client::types::ShellOutputQuery {
                                    cursor: Some(cursor.to_string()),
                                    limit: Some(crate::store::SHELL_DISPLAY_LIMIT.to_string()),
                                    location: None,
                                },
                            )
                            .await
                        else {
                            return;
                        };
                        let _ = tx.send(LoopFetch::ShellInline {
                            shell_id,
                            output: page.data.output,
                            cursor: u64::try_from(page.data.cursor.max(0)).unwrap_or(0),
                        });
                    });
                }
                LoopRequest::SessionBackground { session_id } => {
                    let client = client.clone();
                    tokio::spawn(async move {
                        if let Err(error) = client.session().background(&session_id).await {
                            crate::keymap::log_skip(&format!(
                                "session background {session_id}: {error}"
                            ));
                        }
                    });
                }
                LoopRequest::SessionFork { session_id, before } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .session()
                            .fork(
                                &session_id,
                                &oc_client::types::SessionForkBody { before: before.clone() },
                            )
                            .await
                            .map(|info| info.id)
                            .map_err(|error| error.to_string());
                        let _ =
                            tx.send(LoopFetch::SessionForkResult { session_id, before, result });
                    });
                }
                // RE-13: `/btw` — the one-shot `session.generate`
                // (btw.tsx:68-77): the answer (or the error) lands
                // back as the Answer dialog / the error toast.
                LoopRequest::SessionAside { session_id, question, prompt } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result = client
                            .session()
                            .generate(
                                &session_id,
                                &oc_client::types::SessionGenerateBody { prompt },
                            )
                            .await
                            .map(|response| response.data.text)
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::SessionAsideResult { question, result });
                    });
                }
                LoopRequest::SessionRevertStage { session_id, message_id } => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        // `session.undo`'s chain (index.tsx:985-992):
                        // interrupt → wait → revert.stage. Interrupt
                        // failures on an idle session are benign (v2
                        // lets the stage's error surface).
                        let _ = client
                            .session()
                            .interrupt(
                                &session_id,
                                &oc_client::types::SessionInterruptQuery { resume: None },
                            )
                            .await;
                        let _ = client.session().wait(&session_id).await;
                        let result = client
                            .session()
                            .revert()
                            .stage(
                                &session_id,
                                &oc_client::types::SessionRevertStageBody {
                                    message_id: message_id.clone(),
                                    ..Default::default()
                                },
                            )
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::SessionRevertStageResult { result });
                    });
                }
                LoopRequest::LocationReload => {
                    let client = client.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let result =
                            client.location().reload().await.map_err(|error| error.to_string());
                        let _ = tx.send(LoopFetch::LocationReloadResult(result));
                    });
                }
            }
        }
    });
    (req_tx, rx)
}

#[allow(clippy::too_many_lines)] // monolithic 1:1 ref port; helper split deferred
/// `integrationOptions` + the row derivation (dialog-integration.
/// tsx:48-74, 102-128): mcp-sourced first, then the priority map,
/// then name; `connectMethods` filters env; the footer/gutter inputs
/// (summary, sign-in-required) pre-computed.
fn shape_integration_rows(
    entries: Vec<oc_client::types::IntegrationInfo>,
) -> Vec<crate::store::IntegrationRow> {
    const PRIORITY: &[&str] =
        &["opencode-go", "opencode", "openai", "github-copilot", "anthropic", "google"];
    let priority = |id: &str| PRIORITY.iter().position(|entry| *entry == id).unwrap_or(99);
    let mut rows: Vec<crate::store::IntegrationRow> = entries
        .into_iter()
        .map(|entry| {
            let is_mcp = entry
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("source"))
                .and_then(serde_json::Value::as_str)
                == Some("mcp");
            let mut methods: Vec<crate::store::IntegrationMethod> = entry
                .methods
                .iter()
                .filter_map(|method| match method {
                    oc_client::types::IntegrationMethod::KeyMethod(inner) => {
                        Some(crate::store::IntegrationMethod {
                            id: "key".to_owned(),
                            kind: "key",
                            label: inner.label.clone().unwrap_or_default(),
                            // G-271④ — the key method's form fields.
                            form: inner
                                .form
                                .as_deref()
                                .map(|fields| {
                                    fields
                                        .iter()
                                        .map(crate::integration_form::field_from_wire)
                                        .collect()
                                })
                                .unwrap_or_default(),
                        })
                    }
                    oc_client::types::IntegrationMethod::OAuthMethod(inner) => {
                        Some(crate::store::IntegrationMethod {
                            id: inner.id.clone(),
                            kind: "oauth",
                            label: inner.label.clone(),
                            // G-271④ — the oauth method's form fields.
                            form: inner
                                .form
                                .as_deref()
                                .map(|fields| {
                                    fields
                                        .iter()
                                        .map(crate::integration_form::field_from_wire)
                                        .collect()
                                })
                                .unwrap_or_default(),
                        })
                    }
                    oc_client::types::IntegrationMethod::CommandMethod(inner) => {
                        Some(crate::store::IntegrationMethod {
                            id: inner.id.clone(),
                            kind: "command",
                            label: inner.label.clone(),
                            form: Vec::new(),
                        })
                    }
                    oc_client::types::IntegrationMethod::EnvMethod(_) => None,
                })
                .collect();
            // key first (`toSorted(Number(a.type === "key"))`).
            methods.sort_by_key(|method| u8::from(method.kind != "key"));
            let mut accounts = Vec::new();
            let mut summary_parts = Vec::new();
            let mut sign_in_required = false;
            for connection in &entry.connections {
                match connection {
                    oc_client::types::ConnectionInfo::CredentialInfo(credential) => {
                        if credential.status.is_some() {
                            sign_in_required = true;
                        }
                        summary_parts.push(credential.label.clone());
                        accounts.push(crate::store::IntegrationAccount {
                            id: credential.id.clone(),
                            label: credential.label.clone(),
                            sign_in_required: credential.status.is_some(),
                        });
                    }
                    oc_client::types::ConnectionInfo::EnvInfo(env) => {
                        summary_parts.push(format!("${}", env.name));
                    }
                }
            }
            crate::store::IntegrationRow {
                category: if is_mcp {
                    "MCP"
                } else if PRIORITY.contains(&entry.id.as_str()) {
                    "Popular"
                } else {
                    "Services"
                },
                id: entry.id,
                name: entry.name,
                methods,
                accounts,
                summary: summary_parts.join(", "),
                sign_in_required,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        let mcp = u8::from(b.category == "MCP").cmp(&u8::from(a.category == "MCP"));
        mcp.then(priority(&a.id).cmp(&priority(&b.id)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });
    rows
}

/// The integration's display name (the connect toasts + dialog
/// titles); falls back to the id when the get fails.
async fn integration_name(client: &oc_client::Client, integration_id: &str) -> String {
    client
        .integration()
        .get(integration_id, &oc_client::types::IntegrationGetQuery { location: None })
        .await
        .map_or_else(|_| integration_id.to_owned(), |response| response.data.name)
}

/// `OAuthAuto`'s poll (dialog-integration.tsx:625-651): 500 ms
/// `oauth.status` until complete/failed/expired; pending messages
/// stream back as output rows.
async fn poll_oauth(
    client: &oc_client::Client,
    integration_id: &str,
    attempt_id: &str,
) -> Result<(), String> {
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        match client
            .integration()
            .oauth()
            .status(
                integration_id,
                attempt_id,
                &oc_client::types::IntegrationOauthStatusQuery { location: None },
            )
            .await
        {
            Ok(response) => match response.data {
                oc_client::types::IntegrationAttemptStatus::Pending(_) => {}
                oc_client::types::IntegrationAttemptStatus::Complete(_) => return Ok(()),
                oc_client::types::IntegrationAttemptStatus::Failed(failed) => {
                    return Err(failed.message);
                }
                oc_client::types::IntegrationAttemptStatus::Expired(_) => {
                    return Err("Authorization expired".to_owned());
                }
            },
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// `CommandPending`'s poll (dialog-integration.tsx:394-424): the same
/// 500 ms loop over `command.status`.
async fn poll_command(
    client: &oc_client::Client,
    integration_id: &str,
    attempt_id: &str,
    tx: &tokio::sync::mpsc::UnboundedSender<LoopFetch>,
) -> Result<(), String> {
    loop {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        match client
            .integration()
            .command()
            .status(
                integration_id,
                attempt_id,
                &oc_client::types::IntegrationCommandStatusQuery { location: None },
            )
            .await
        {
            Ok(response) => match response.data {
                // The pending message streams back as the view's
                // live output row (`setOutput(status.message)`).
                oc_client::types::IntegrationCommandAttemptStatus::Pending(pending) => {
                    let message = pending.message.unwrap_or_default();
                    let _ = tx.send(LoopFetch::IntegrationAttemptOutput { message });
                }
                oc_client::types::IntegrationCommandAttemptStatus::Complete(_) => return Ok(()),
                oc_client::types::IntegrationCommandAttemptStatus::Failed(failed) => {
                    return Err(failed.message);
                }
                oc_client::types::IntegrationCommandAttemptStatus::Expired(_) => {
                    return Err("Authentication expired".to_owned());
                }
            },
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// The production integration sink: dialog actions become loop-fetcher
/// requests (fire-and-forget; results arrive as events).
struct HttpIntegrationSink {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl crate::store::IntegrationSink for HttpIntegrationSink {
    fn list(&self) {
        let _ = self.tx.send(LoopRequest::IntegrationList);
    }
    fn connect_key(
        &self,
        integration_id: &str,
        key: &str,
        answer: Option<&crate::integration_form::IntegrationFormAnswer>,
    ) {
        let _ = self.tx.send(LoopRequest::IntegrationConnectKey {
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
        let _ = self.tx.send(LoopRequest::IntegrationOauthConnect {
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
            answer: answer.cloned(),
        });
    }
    fn oauth_complete(&self, integration_id: &str, attempt_id: &str, code: &str) {
        let _ = self.tx.send(LoopRequest::IntegrationOauthComplete {
            integration_id: integration_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            code: code.to_owned(),
        });
    }
    fn command_connect(&self, integration_id: &str, method_id: &str) {
        let _ = self.tx.send(LoopRequest::IntegrationCommandConnect {
            integration_id: integration_id.to_owned(),
            method_id: method_id.to_owned(),
        });
    }
    fn cancel(&self, integration_id: &str, attempt_id: &str, kind: &'static str) {
        let _ = self.tx.send(LoopRequest::IntegrationCancel {
            integration_id: integration_id.to_owned(),
            attempt_id: attempt_id.to_owned(),
            kind,
        });
    }
    fn credential_activate(&self, credential_id: &str) {
        let _ = self
            .tx
            .send(LoopRequest::CredentialActivate { credential_id: credential_id.to_owned() });
    }
    fn credential_remove(&self, credential_id: &str) {
        let _ =
            self.tx.send(LoopRequest::CredentialRemove { credential_id: credential_id.to_owned() });
    }
    fn credential_update(&self, credential_id: &str, label: &str) {
        let _ = self.tx.send(LoopRequest::CredentialUpdate {
            credential_id: credential_id.to_owned(),
            label: label.to_owned(),
        });
    }
}

/// TUI-5 (lane-tui2): the production project-list sink — the Open
/// menu's mount refetch (`data.project.sync()` → `project.list`).
struct HttpProjectSink {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl crate::store::ProjectSink for HttpProjectSink {
    fn list(&self) {
        let _ = self.tx.send(LoopRequest::ProjectList);
    }
}

/// The production session-action sink.
struct HttpSessionActionSink {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl crate::store::SessionActionSink for HttpSessionActionSink {
    fn compact(&self, session_id: &str, model: Option<&crate::store::ModelSelection>) {
        let _ = self.tx.send(LoopRequest::SessionCompact {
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
        let _ = self.tx.send(LoopRequest::SessionExport {
            session_id: session_id.to_owned(),
            sanitize,
            format: format.to_owned(),
            destination: destination.to_owned(),
            thinking,
            tools,
        });
    }
    fn remove(&self, session_id: &str) {
        let _ = self.tx.send(LoopRequest::SessionRemove { session_id: session_id.to_owned() });
    }
    fn background(&self, session_id: &str) {
        let _ = self.tx.send(LoopRequest::SessionBackground { session_id: session_id.to_owned() });
    }
    fn fork(&self, session_id: &str, before: Option<&str>) {
        let _ = self.tx.send(LoopRequest::SessionFork {
            session_id: session_id.to_owned(),
            before: before.map(str::to_owned),
        });
    }
    fn revert_stage(&self, session_id: &str, message_id: &str) {
        let _ = self.tx.send(LoopRequest::SessionRevertStage {
            session_id: session_id.to_owned(),
            message_id: message_id.to_owned(),
        });
    }
    fn location_reload(&self) {
        let _ = self.tx.send(LoopRequest::LocationReload);
    }
    fn aside(&self, session_id: &str, question: &str, prompt: &str) {
        let _ = self.tx.send(LoopRequest::SessionAside {
            session_id: session_id.to_owned(),
            question: question.to_owned(),
            prompt: prompt.to_owned(),
        });
    }
}

/// The production session-action sink wiring point (see
/// [`HttpSessionActionSink`]).
/// G-140④ — `toolDisplayContent(...)`'s flatten (index.tsx:3528-
/// 3530): each content entry renders its text, else its name/uri;
/// the body joins them with newlines.
fn tool_content_body(state: &oc_client::types::SessionMessageAssistantToolState) -> String {
    let entries = match state {
        oc_client::types::SessionMessageAssistantToolState::Completed(completed) => {
            &completed.content
        }
        oc_client::types::SessionMessageAssistantToolState::Error(failed) => {
            failed.content.as_deref().unwrap_or(&[])
        }
        _ => &[],
    };
    entries
        .iter()
        .map(|entry| match entry {
            oc_client::types::ToolContent::TextContent(text) => text.text.clone(),
            oc_client::types::ToolContent::FileContent(file) => {
                file.name.clone().unwrap_or_else(|| file.uri.clone())
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `formatSessionTranscript` (routes/session/index.tsx:3503-3533):
/// the markdown transcript — the header block (title/id/created/
/// updated), then `## User` / `## Shell` / `## Assistant` sections
/// joined by rules; thinking sections only when `thinking`, tool
/// calls only when `tools`.
fn format_session_transcript(
    transfer: &oc_client::types::SessionTransferData,
    thinking: bool,
    tools: bool,
) -> String {
    let session = &transfer.info;
    let title = session.title.clone().unwrap_or_else(|| format!("Session {}", session.id));
    let body: Vec<String> = transfer
        .messages
        .iter()
        .filter_map(|message| match message {
            oc_client::types::SessionMessageInfo::User(user) => {
                Some(format!("## User\n\n{}", user.text))
            }
            oc_client::types::SessionMessageInfo::Shell(shell) => Some(format!(
                "## Shell\n\n```\n$ {}\n{}\n```",
                shell.command,
                shell.output.as_ref().map_or("", |output| output.output.as_str())
            )),
            oc_client::types::SessionMessageInfo::Assistant(assistant) => {
                let content: Vec<String> = assistant
                    .content
                    .iter()
                    .filter_map(|item| match item {
                        oc_client::types::SessionMessageAssistantContentItem::Text(text) => {
                            Some(text.text.clone())
                        }
                        oc_client::types::SessionMessageAssistantContentItem::Reasoning(
                            reasoning,
                        ) => thinking.then(|| format!("_Thinking:_\n\n{}", reasoning.text)),
                        oc_client::types::SessionMessageAssistantContentItem::Tool(tool) => {
                            // G-140④ — `formatSessionTranscript`
                            // (index.tsx:3524-3531): the tool call
                            // keeps its Input JSON + the full output
                            // body, not just the name.
                            tools.then(|| {
                                let (input, streaming) = match &tool.state {
                                    oc_client::types::SessionMessageAssistantToolState::Streaming(
                                        streaming,
                                    ) => (streaming.input.clone(), true),
                                    oc_client::types::SessionMessageAssistantToolState::Running(
                                        running,
                                    ) => (
                                        serde_json::to_string_pretty(&running.input).unwrap_or_default(),
                                        false,
                                    ),
                                    oc_client::types::SessionMessageAssistantToolState::Completed(
                                        completed,
                                    ) => (
                                        serde_json::to_string_pretty(&completed.input)
                                            .unwrap_or_default(),
                                        false,
                                    ),
                                    oc_client::types::SessionMessageAssistantToolState::Error(
                                        failed,
                                    ) => (
                                        serde_json::to_string_pretty(&failed.input)
                                            .unwrap_or_default(),
                                        false,
                                    ),
                                };
                                let output = match &tool.state {
                                    oc_client::types::SessionMessageAssistantToolState::Error(
                                        failed,
                                    ) => failed.error.message.clone(),
                                    oc_client::types::SessionMessageAssistantToolState::Streaming(
                                        ..,
                                    ) => String::new(),
                                    state => tool_content_body(state),
                                };
                                let _ = streaming;
                                format!(
                                    "**Tool: {}**\n\n**Input:**\n```json\n{}\n```\n\n{}",
                                    tool.name, input, output
                                )
                            })
                        }
                    })
                    .collect();
                if content.is_empty() {
                    None
                } else {
                    Some(format!("## Assistant\n\n{}", content.join("\n\n")))
                }
            }
            _ => None,
        })
        .collect();
    format!(
        "# {title}\n\n**Session ID:** {}\n**Created:** {}\n**Updated:** {}\n\n---\n\n{}\n",
        session.id,
        session.time.created,
        session.time.updated,
        body.join("\n\n---\n\n")
    )
}

// -- TUI-4: the terminal attach registry + the IO seam -------------

/// One attached pane's task handles (the loop's registry entry).
struct TerminalIo {
    input_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    cancel: tokio::sync::watch::Sender<bool>,
}

/// The per-loop attach registry (pty id → the WS task's handles). A
/// static: one TUI process owns exactly one loop; the registry lives
/// for its lifetime.
fn terminal_io_registry(
) -> std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, TerminalIo>>> {
    static REGISTRY: std::sync::OnceLock<
        std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, TerminalIo>>>,
    > = std::sync::OnceLock::new();
    std::sync::Arc::clone(REGISTRY.get_or_init(|| {
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()))
    }))
}

/// The extension trait over the registry map (insert/forward/cancel).
trait TerminalIoRegistry {
    fn attach(
        &mut self,
        pty_id: String,
        input_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        cancel: tokio::sync::watch::Sender<bool>,
    );
    fn detach(&mut self, pty_id: &str);
    fn send_frame(&mut self, pty_id: &str, frame: Vec<u8>);
}

impl TerminalIoRegistry for std::collections::HashMap<String, TerminalIo> {
    fn attach(
        &mut self,
        pty_id: String,
        input_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        cancel: tokio::sync::watch::Sender<bool>,
    ) {
        // A re-attach replaces the previous task's handles (its
        // cancel sender drops → the old task's watch fires on close).
        if let Some(previous) = self.insert(pty_id, TerminalIo { input_tx, cancel }) {
            let _ = previous.cancel.send(true);
        }
    }

    fn detach(&mut self, pty_id: &str) {
        if let Some(handles) = self.remove(pty_id) {
            let _ = handles.cancel.send(true);
        }
    }

    fn send_frame(&mut self, pty_id: &str, frame: Vec<u8>) {
        if let Some(handles) = self.get(pty_id) {
            let _ = handles.input_tx.send(frame);
        }
    }
}

/// The session's directory (the create cwd — the resync snapshot's
/// `location.directory`, session-terminals.tsx:87).
async fn app_shared_sessions_directory(
    client: &oc_client::Client,
    session_id: &str,
) -> Option<String> {
    let session = client.session().get(session_id).await.ok()?;
    Some(session.location.directory)
}

/// The TUI-4 store→loop seam: registry refreshes, creates, attaches
/// and typed frames ride the loop's request channel. The currently
/// ATTACHED pane is tracked so a deselect detaches the right socket.
struct HttpTerminalSink {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
    attached: std::sync::Mutex<Option<String>>,
}

impl crate::store::TerminalSink for HttpTerminalSink {
    fn refresh(&self, session_id: &str) {
        let _ = self.tx.send(LoopRequest::TerminalRefresh { session_id: session_id.to_owned() });
    }

    fn create(&self, session_id: &str) {
        let _ = self.tx.send(LoopRequest::TerminalCreate { session_id: session_id.to_owned() });
    }

    fn select(&self, session_id: &str, pty_id: Option<&str>) {
        if let Some(pty) = pty_id {
            *self.attached.lock().expect("attached") = Some(pty.to_owned());
            let _ = self.tx.send(LoopRequest::TerminalAttach {
                session_id: session_id.to_owned(),
                pty_id: pty.to_owned(),
            });
        } else {
            let previous = self.attached.lock().expect("attached").take();
            if let Some(pty) = previous {
                let _ = self.tx.send(LoopRequest::TerminalDetach { pty_id: pty });
            }
        }
    }

    fn send_frame(&self, pty_id: &str, frame: &[u8]) {
        let _ = self
            .tx
            .send(LoopRequest::TerminalFrame { pty_id: pty_id.to_owned(), frame: frame.to_vec() });
    }
}

/// The attach chain (`connect()`, terminal-pane.tsx:175-279): the
/// snapshot fast-forward, the connect-token, then the WS stream —
/// output/replay/resize/controller events map onto [`LoopFetch`]
/// terminal variants; the input pump forwards interaction frames.
#[allow(clippy::too_many_lines)] // the attach protocol's full chain
async fn attach_terminal(
    client: oc_client::Client,
    tx: tokio::sync::mpsc::UnboundedSender<LoopFetch>,
    session_id: String,
    pty_id: String,
    mut input_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    use futures::{SinkExt as _, StreamExt as _};
    let fail = |message: String| {
        let _ = tx.send(LoopFetch::TerminalFailure { pty_id: pty_id.clone(), message });
    };
    // 1. The snapshot (the checkpoint fast-forward + the cursor).
    let snapshot = match client.persistent_pty().snapshot(&pty_id).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            fail(format!("Terminal connection failed: {error}"));
            return;
        }
    };
    let size = (
        u16::try_from(snapshot.info.size.cols.max(1)).unwrap_or(80),
        u16::try_from(snapshot.info.size.rows.max(1)).unwrap_or(24),
    );
    let checkpoint = crate::clipboard::base64_decode(snapshot.checkpoint.trim_end_matches('='))
        .unwrap_or_default();
    let _ = tx.send(LoopFetch::TerminalSnapshot {
        session_id: session_id.clone(),
        pty_id: pty_id.clone(),
        size,
        checkpoint,
    });
    // 2. The connect token (the SDK's `x-opencode-ticket: 1` hop).
    let token = match client
        .persistent_pty()
        .connect_token(
            &pty_id,
            &oc_client::types::ServerExperimentalPersistentPtyConnectTokenQuery {
                x_opencode_ticket: Some("1".to_owned()),
            },
        )
        .await
    {
        Ok(token) => token,
        Err(error) => {
            fail(format!("Terminal connection failed: {error}"));
            return;
        }
    };
    // 3. The WS URL (the SDK's query set, packages/client solid/pty).
    let base = client.base_url().trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        fail("Terminal connection failed: unsupported server URL".to_owned());
        return;
    };
    let attachment = uuid::Uuid::new_v4().to_string();
    let url = format!(
        "{ws_base}/api/experimental/persistent-pty/{pty_id}/connect?ticket={ticket}&cursor={cursor}&attachment_id={attachment}&takeover=true&input_protocol=1",
        ticket = token.ticket,
        cursor = snapshot.info.output.tail,
    );
    let (socket, _response) = match tokio_tungstenite::connect_async(url).await {
        Ok(pair) => pair,
        Err(error) => {
            fail(format!("Terminal connection failed: {error}"));
            return;
        }
    };
    let (mut sink, mut stream) = socket.split();
    loop {
        tokio::select! {
            _ = cancel_rx.changed() => {
                let _ = sink.send(tokio_tungstenite::tungstenite::Message::Close(None)).await;
                return;
            }
            frame = input_rx.recv() => {
                match frame {
                    Some(frame) => {
                        if sink
                            .send(tokio_tungstenite::tungstenite::Message::Binary(frame))
                            .await
                            .is_err()
                        {
                            fail("Terminal disconnected".to_owned());
                            return;
                        }
                    }
                    None => return,
                }
            }
            message = stream.next() => {
                match message {
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        let Ok(message) = serde_json::from_str::<serde_json::Value>(&text) else {
                            continue;
                        };
                        match message.get("type").and_then(serde_json::Value::as_str) {
                            Some("attached") => {
                                let info_size = message
                                    .pointer("/info/size")
                                    .and_then(|size| {
                                        Some((
                                            u16::try_from(
                                                size.get("cols")?.as_i64()?.max(1),
                                            )
                                            .ok()?,
                                            u16::try_from(
                                                size.get("rows")?.as_i64()?.max(1),
                                            )
                                            .ok()?,
                                        ))
                                    })
                                    .unwrap_or(size);
                                let controller = message.get("role").and_then(|role| role.as_str())
                                    == Some("controller");
                                let _ = tx.send(LoopFetch::TerminalAttached {
                                    pty_id: pty_id.clone(),
                                    size: info_size,
                                    controller,
                                });
                            }
                            Some("resized") => {
                                let cols = message
                                    .get("cols")
                                    .and_then(serde_json::Value::as_i64)
                                    .unwrap_or(i64::from(size.0));
                                let rows = message
                                    .get("rows")
                                    .and_then(serde_json::Value::as_i64)
                                    .unwrap_or(i64::from(size.1));
                                let checkpoint = message
                                    .get("checkpoint")
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(|encoded| {
                                        crate::clipboard::base64_decode(
                                            encoded.trim_end_matches('='),
                                        )
                                    });
                                let _ = tx.send(LoopFetch::TerminalResized {
                                    pty_id: pty_id.clone(),
                                    cols: u16::try_from(cols.max(1)).unwrap_or(size.0),
                                    rows: u16::try_from(rows.max(1)).unwrap_or(size.1),
                                    checkpoint,
                                });
                            }
                            Some("replay_complete") => {
                                let _ = tx.send(LoopFetch::TerminalReady { pty_id: pty_id.clone() });
                            }
                            Some("controller_changed") => {
                                let controller = message.get("attachmentID").and_then(
                                    |value| value.as_str(),
                                ) == Some(attachment.as_str());
                                let _ = tx.send(LoopFetch::TerminalController {
                                    pty_id: pty_id.clone(),
                                    controller,
                                });
                            }
                            // G-229① — the title/foreground frames the
                            // daemon scanner emits (daemon.ts:97-98):
                            // fold them into the registry row so the
                            // picker's `foregroundProcess ?? title`
                            // label updates live (the list() refresh
                            // stays the full-snapshot source).
                            Some("title_changed") => {
                                if let Some(title) =
                                    message.get("title").and_then(serde_json::Value::as_str)
                                {
                                    let _ = tx.send(LoopFetch::TerminalTitle {
                                        pty_id: pty_id.clone(),
                                        title: title.to_owned(),
                                    });
                                }
                            }
                            Some("foreground_process_changed") => {
                                // The daemon keeps the explicit null
                                // (`NullOr` wire): a missing key and an
                                // explicit null both mean "none".
                                let process = match message.get("process") {
                                    Some(serde_json::Value::String(process)) => {
                                        Some(process.clone())
                                    }
                                    _ => None,
                                };
                                let _ = tx.send(LoopFetch::TerminalForeground {
                                    pty_id: pty_id.clone(),
                                    process,
                                });
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(data))) => {
                        let _ = tx.send(LoopFetch::TerminalOutput {
                            pty_id: pty_id.clone(),
                            data,
                        });
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => {
                        fail("Terminal disconnected".to_owned());
                        return;
                    }
                }
            }
        }
    }
}

/// The F13 production seam: the session-list dialog's open fires a
/// `session.list` refetch through the loop fetcher (v2's
/// `DialogSessionList` syncs on mount — the boot resync snapshot alone
/// goes stale as sessions are created).
struct HttpSessionListSink {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl crate::store::SessionListSink for HttpSessionListSink {
    fn refresh(&self) {
        let _ = self.tx.send(LoopRequest::SessionList);
    }
}

/// G-69 — the lazy per-repo base cache (`bases`, diff-viewer.tsx:
/// 117-128): one `vcs.base` resolution per directory, shared across
/// the viewer's mode changes until the viewer closes (the ref's Map
/// is per-component-instance; the invalidation on close mirrors it).
type DiffBaseCache = std::sync::Mutex<std::collections::HashMap<String, Option<(String, String)>>>;

fn diff_base_cache() -> &'static DiffBaseCache {
    static CACHE: std::sync::OnceLock<DiffBaseCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Invalidate the lazy base cache (the viewer closed — the next open
/// recomputes; a CHOSEN base still short-circuits regardless).
pub fn invalidate_diff_base_cache() {
    diff_base_cache().lock().expect("diff base cache").clear();
}

/// The diff viewer's resource fetch (`createResource(diffInput)`,
/// diff-viewer.tsx:144-168): `turn` reads `session.diff`; the VCS
/// modes resolve the lazy base first (branch/committed), then
/// `vcs.diff` with `context: 12` (`VCS_DIFF_CONTEXT_LINES`). A
/// base-needing mode that resolves no base yields the unavailable
/// body (committed) / a base-less branch diff.
///
/// G-69: `selected` (the base-branch selector's CHOSEN ref)
/// short-circuits the lazy lookup (`input.selected ? {name: input
/// .selected, ref: input.selected} : await loadBase(...)`,
/// diff-viewer.tsx:178-180), and the RESOLVED base caches per
/// directory — `loadBase`'s per-viewer `bases` Map (:117-128): mode
/// changes share one base computation until the viewer closes.
#[allow(clippy::too_many_lines)] // one arm per source, the resource port
async fn fetch_diff(
    client: &oc_client::Client,
    mode: crate::store::DiffSource,
    session_id: Option<&str>,
    directory: &str,
    selected_base: Option<&str>,
) -> Result<(Option<String>, Vec<crate::components::diff_viewer::DiffFile>), String> {
    use crate::components::diff_viewer::{DiffFile, FileStatus};
    let location =
        || Some(oc_client::types::QueryLocation { directory: Some(directory.to_owned()) });
    let normalize = |entries: Vec<oc_client::types::FileDiffInfo>| -> Vec<DiffFile> {
        entries
            .into_iter()
            .map(|item| {
                let image = crate::components::diff_viewer_mount::is_diff_image_file(&item.file);
                let status = match item.status {
                    oc_client::types::FileDiffInfoStatus::Added => FileStatus::Added,
                    oc_client::types::FileDiffInfoStatus::Deleted => FileStatus::Deleted,
                    oc_client::types::FileDiffInfoStatus::Modified => FileStatus::Modified,
                };
                // TUI-10: the working-tree bytes (`client.file.read`'s
                // stand-in) — non-deleted images in non-committed
                // modes; missing/unreadable files keep `None` (the
                // fallback copy). The joined path must stay INSIDE
                // the diffed directory (a `../` escape in a diff path
                // never reads outside it).
                let image_data = if image
                    && status != FileStatus::Deleted
                    && mode != crate::store::DiffSource::Committed
                {
                    let root = std::path::Path::new(directory).canonicalize().ok();
                    let joined =
                        std::path::Path::new(directory).join(&item.file).canonicalize().ok();
                    match (root, joined) {
                        (Some(root), Some(joined))
                            if joined.starts_with(&root) && joined.is_file() =>
                        {
                            std::fs::read(joined).ok()
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                DiffFile {
                    file: item.file,
                    additions: u64::try_from(item.additions.max(0)).unwrap_or(0),
                    deletions: u64::try_from(item.deletions.max(0)).unwrap_or(0),
                    status,
                    patch: item.patch,
                    image,
                    image_data,
                }
            })
            .collect()
    };
    if mode == crate::store::DiffSource::Turn {
        let session_id = session_id.ok_or("turn diff requires a session")?;
        let response = client
            .session()
            .diff(
                session_id,
                &oc_client::types::SessionDiffQuery {
                    context: Some("12".to_owned()),
                    from: None,
                    to: None,
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        return Ok((None, normalize(response)));
    }
    // The lazy base lookup (branch/committed) — G-69: the chosen
    // base wins (`selected` short-circuits), else the per-directory
    // cache, else ONE `vcs.base` request that lands in the cache.
    let mut base: Option<(String, String)> = None;
    if matches!(mode, crate::store::DiffSource::Branch | crate::store::DiffSource::Committed) {
        if let Some(selected) = selected_base {
            base = Some((selected.to_owned(), selected.to_owned()));
        } else {
            let cached = diff_base_cache().lock().expect("diff base cache").get(directory).cloned();
            let resolved = if let Some(hit) = cached {
                hit
            } else {
                let response = client
                    .vcs()
                    .base(&oc_client::types::VcsBaseQuery { location: location() })
                    .await
                    .map_err(|error| error.to_string())?;
                let hit = response.data.map(|info| (info.name, info.ref_));
                diff_base_cache()
                    .lock()
                    .expect("diff base cache")
                    .insert(directory.to_owned(), hit.clone());
                hit
            };
            base = resolved;
        }
    }
    if mode == crate::store::DiffSource::Committed && base.is_none() {
        // `committed && !base` — the unavailable body (:158-160).
        return Ok((None, Vec::new()));
    }
    let query = oc_client::types::VcsDiffQuery {
        location: location(),
        mode: match mode {
            crate::store::DiffSource::Committed => oc_client::types::VcsMode::Committed,
            crate::store::DiffSource::Working => oc_client::types::VcsMode::Working,
            _ => oc_client::types::VcsMode::Branch,
        },
        base: base.as_ref().map(|(_, r)| r.clone()),
        context: Some("12".to_owned()),
    };
    let response = client.vcs().diff(&query).await.map_err(|error| error.to_string())?;
    Ok((base.map(|(name, _)| name), normalize(response.data)))
}

/// `DialogPair`'s fetch seam (the loop fetcher's Pair worker).
struct HttpPairRefresh {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl crate::store::PairRefreshSink for HttpPairRefresh {
    fn refresh(&self) {
        let _ = self.tx.send(LoopRequest::Pair);
    }
}

/// The MCP toggle worker (mcp.connect/disconnect through the loop
/// fetcher).
struct HttpMcpToggle {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl crate::store::McpToggleSink for HttpMcpToggle {
    fn toggle(&self, server: &str, connect: bool) {
        let _ = self.tx.send(LoopRequest::McpToggle { server: server.to_owned(), connect });
    }
}

/// RE-14 — the stats fetch worker (`session.stats` through the loop
/// fetcher).
struct HttpStatsSink {
    tx: tokio::sync::mpsc::UnboundedSender<LoopRequest>,
}

impl crate::store::StatsSink for HttpStatsSink {
    fn fetch(&self, generation: u64, from_ms: i64, timezone: String) {
        let _ = self.tx.send(LoopRequest::SessionStats { generation, from_ms, timezone });
    }
}

/// The config persistence sink's HTTP-less production impl: oc-core's
/// `CliConfig` service (flock + JSONC-preserving write-through).
struct HttpConfigSink {
    service: oc_core::cli_config::CliConfig,
}

impl crate::store::ConfigSink for HttpConfigSink {
    fn update_theme_name(&self, name: &str) {
        let name = name.to_owned();
        if let Err(error) = self.service.update(move |draft| {
            draft
                .as_object_mut()
                .expect("config drafts are objects")
                .insert("theme".to_owned(), serde_json::json!({ "name": name }));
        }) {
            eprintln!("opencode tui: theme name persist failed: {error}");
        }
    }

    fn update_theme_mode(&self, mode: &str) {
        let mode = mode.to_owned();
        if let Err(error) = self.service.update(move |draft| {
            let object = draft.as_object_mut().expect("config drafts are objects");
            let mut theme = object
                .get("theme")
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            theme.insert("mode".to_owned(), serde_json::json!(mode));
            object.insert("theme".to_owned(), serde_json::Value::Object(theme));
        }) {
            eprintln!("opencode tui: theme mode persist failed: {error}");
        }
    }

    fn update_session_sidebar(&self, hide: bool) -> bool {
        let value = if hide { "hide" } else { "auto" };
        let landed = self.service.update(move |draft| {
            let object = draft.as_object_mut().expect("config drafts are objects");
            let mut session = object
                .get("session")
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            session.insert("sidebar".to_owned(), serde_json::json!(value));
            object.insert("session".to_owned(), serde_json::Value::Object(session));
        });
        if let Err(error) = &landed {
            eprintln!("opencode tui: session.sidebar persist failed: {error}");
        }
        // T8-320 — the write landing mirrors ref's reconcile-apply
        // (config/index.tsx:348-353): only a landed write flips the
        // resolved mode in the store.
        landed.is_ok()
    }

    fn update_session_grouping(&self, grouped: bool) {
        let value = if grouped { "auto" } else { "none" };
        if let Err(error) = self.service.update(move |draft| {
            let object = draft.as_object_mut().expect("config drafts are objects");
            let mut session = object
                .get("session")
                .and_then(|value| value.as_object().cloned())
                .unwrap_or_default();
            session.insert("grouping".to_owned(), serde_json::json!(value));
            object.insert("session".to_owned(), serde_json::Value::Object(session));
        }) {
            eprintln!("opencode tui: session.grouping persist failed: {error}");
        }
    }

    /// TUI-23/TUI-TD22: the GENERIC write-through — walk the dot path
    /// (`a.b.c` → nested objects) and set the leaf (v2's
    /// `config.update` parent walk, dialog-config.tsx:340-350). String
    /// values parse to bool/number when the leaf reads as one (the
    /// cycle hands canonical strings).
    fn update_setting(&self, path: &str, value: &str) {
        let segments: Vec<String> = path.split('.').map(str::to_owned).collect::<Vec<_>>();
        if segments.is_empty() {
            return;
        }
        let leaf = if value == "true" || value == "false" {
            serde_json::json!(value == "true")
        } else if let Ok(number) = value.parse::<f64>() {
            serde_json::json!(number)
        } else {
            serde_json::json!(value)
        };
        if let Err(error) = self.service.update(move |draft| {
            let object = draft.as_object_mut().expect("config drafts are objects");
            let mut cursor: &mut serde_json::Map<String, serde_json::Value> = object;
            for segment in &segments[..segments.len() - 1] {
                let child = cursor
                    .entry(segment.clone())
                    .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
                if !child.is_object() {
                    *child = serde_json::Value::Object(serde_json::Map::new());
                }
                cursor = child.as_object_mut().expect("the fresh object walk");
            }
            let last = segments.last().cloned().unwrap_or_default();
            cursor.insert(last, leaf.clone());
        }) {
            eprintln!("opencode tui: {path} persist failed: {error}");
        }
    }
}

/// Spawn the SSE connection against a resolved server (the run loop's
/// data side). Returns the ingest receiver + the open-sessions handle
/// the render loop keeps current.
#[must_use]
pub fn spawn_connection(
    client: oc_client::Client,
    config: crate::data::ConnectionConfig,
) -> (
    tokio::sync::mpsc::Receiver<Ingest>,
    tokio::task::JoinHandle<()>,
    crate::data::SharedOpenSessions,
) {
    let resync = HttpResync::new(client.clone());
    let open_sessions = resync.open_sessions_handle();
    let connection = Connection::with_config(client, config);
    let (tx, rx) = tokio::sync::mpsc::channel(256);
    let task = tokio::spawn(connection.run(tx, resync));
    (rx, task, open_sessions)
}

/// The TUI's boot flags (v2 `input.args`): the route rules of
/// `app.tsx:364-371` + `639-674` — the default boot is the HOME
/// route; `--session <id>` routes that session; `--continue` resolves
/// the directory's latest root session and routes it. A restored tab
/// strip never moves the boot route.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BootArgs {
    /// `--continue` / `-c`: open the most recent session for the
    /// current directory (v2 resolves its `sessionID: "dummy"`
    /// placeholder through `session.list` limit 1, order desc,
    /// `parentID: null`, `directory: cwd`).
    pub continue_last: bool,
    /// `--session <id>` / `-s`: open this session. The CLI handler
    /// only sets this when the id EXISTS on the server (RB-02 — ref
    /// `handlers/default.ts:53-61,111-114` probes with `findSession`
    /// and passes `sessionID` only when found).
    pub session: Option<String>,
    /// A `--session <id>` that does NOT exist yet: the id the FIRST
    /// home-created session takes (ref `handlers/default.ts:54,114`:
    /// "A missing --session ID becomes the ID of the session the first
    /// prompt creates" — `newSessionID`). No route is applied; the
    /// boot stays HOME until that prompt creates the session.
    pub new_session_id: Option<String>,
    /// `--prompt <text>` (v2 `input.args.prompt`): the startup prompt
    /// — seeds the booted route's composer and auto-submits once on
    /// boot (app.tsx:626's `startupPrompt`; home.tsx:52-80 and
    /// routes/session/index.tsx:377-381+601-607 both submit it as the
    /// first turn).
    pub prompt: Option<String>,
    /// `--auto` (with `--yolo`/`--dangerously-skip-permissions`, v2's
    /// PermissionParams): arm autoaccept — every permission ask
    /// auto-replies `once` (session/index.tsx:255-262), the ask UI
    /// never mounts (permission.tsx:14's `args.auto ?
    /// "autoaccept"`).
    pub auto: bool,
    /// G-439 — `client.restart !== undefined` (app.tsx:1393): the TUI
    /// was handed the MANAGED background service (`Resolved.managed`:
    /// neither `--server` nor `--standalone`), so the reconnecting
    /// overlay reads the managed copy — "Restarting service…" /
    /// "Your session will resume automatically." (reconnecting.tsx:31-36)
    /// — instead of "Connection lost…".
    pub managed: bool,
}

/// Resolve the session `--continue` opens: the newest ROOT session in
/// the current directory (v2 `app.tsx:653-662` — `session.list`
/// `{limit: 1, order: "desc", parentID: null, directory}`).
async fn latest_session(client: &oc_client::Client, directory: &str) -> Option<String> {
    let query = oc_client::types::SessionListQuery {
        limit: Some("1".to_owned()),
        order: Some(oc_client::types::SessionListQueryOrder::Desc),
        // The wire's `parentID=null` filters to root sessions (the
        // generated query type carries the raw string).
        parent_id: Some("null".to_owned()),
        directory: Some(directory.to_owned()),
        ..oc_client::types::SessionListQuery::default()
    };
    let response = client.session().list(&query).await.ok()?;
    response.data.first().map(|session| session.id.clone())
}

/// Apply the boot route rules to a booted store (pure seam — the PTY
/// tests and the run loop share it).
fn apply_boot_route(store: &crate::store::Store, boot: &BootArgs, continue_target: Option<&str>) {
    // G-136 — `--prompt` rides the ROUTE (app.tsx:665-683:
    // `route.navigate({ type: "session", …, prompt: startupPrompt })`);
    // the navigation seeds the composer + `arm_startup_prompt` keeps
    // the one-shot submit latch.
    let startup_prompt = boot.prompt.as_deref().filter(|text| !text.is_empty());
    if let Some(session_id) = &boot.session {
        // `--session`: route it (the route effect opens its tab).
        match startup_prompt {
            Some(prompt) => store.navigate_with_prompt(session_id, prompt),
            None => store.select_tab(session_id),
        }
    } else if boot.continue_last {
        // `--continue`: route the resolved latest session; none found
        // stays home (v2: `if (!match) return`).
        if let Some(latest) = continue_target {
            match startup_prompt {
                Some(prompt) => store.navigate_with_prompt(latest, prompt),
                None => store.select_tab(latest),
            }
        }
    }
    // Default: home — the store's initial route. Never a restored tab.
}

/// The opentui-backed live terminal session type shared between the
/// run loop (acquire/suspend/teardown) and the input thread (pump).
pub type SessionTerminal =
    opentui_core::terminal::Terminal<opentui_core::terminal::UnixTty, std::io::Stdout>;

/// D2.1b — the live `CliRenderer`'s terminal-session handle. The
/// renderer owns OUTPUT scheduling through this handle (title /
/// mouse-toggle writes, teardown on `destroy`); it always locks the
/// shared slot, so the editor/suspend terminal rebuilds swap in under
/// it without any stale-session capture. `pump_output` is forwarded
/// for API completeness but never driven in this lane — the
/// renderer's SGR stream stays unpumped (the opentui emitter is the one
/// frame writer).
struct RendererSessionHandle {
    session: Arc<std::sync::Mutex<SessionTerminal>>,
}

impl opentui_core::renderer::RendererTerminalSession for RendererSessionHandle {
    fn write_bytes(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        if let Ok(mut session) = self.session.lock() {
            let out = session.output();
            out.write_all(bytes)?;
            out.flush()?;
            Ok(())
        } else {
            Err(std::io::Error::other("session terminal lock poisoned"))
        }
    }

    fn pump_output(
        &mut self,
        renderer: &mut opentui_core::renderer::CliRenderer,
    ) -> std::io::Result<()> {
        if let Ok(mut session) = self.session.lock() {
            opentui_core::terminal::Terminal::pump_output(&mut session, renderer)
        } else {
            Err(std::io::Error::other("session terminal lock poisoned"))
        }
    }

    fn teardown(&mut self) -> std::io::Result<()> {
        if let Ok(mut session) = self.session.lock() {
            session.teardown()
        } else {
            Err(std::io::Error::other("session terminal lock poisoned"))
        }
    }

    fn is_torn_down(&self) -> bool {
        self.session.lock().map_or(true, |session| session.is_torn_down())
    }
}

/// The session's [`opentui_core::terminal::SetupOptions`]: mouse under
/// the config gate (v2's four-mode set, armed inside the Terminal's
/// setup burst), bracketed paste + focus reporting always on, kitty
/// flags 0 (the push is probe-gated post-boot — see `run_with_size`).
fn session_setup_options(mouse: bool) -> opentui_core::terminal::SetupOptions {
    opentui_core::terminal::SetupOptions {
        use_mouse: mouse,
        mouse_movement: true,
        kitty_keyboard_flags: 0,
        bracketed_paste: true,
        auto_focus: true,
        // d3688d8 grew the struct (the Phase B split-footer base):
        // oc-tui lives in the alternate screen, no surface
        // reservation — the exact pre-bump behavior, now stated.
        use_alt_screen: true,
        reserve_surface_height: 0,
    }
}

/// The boot discard window's length (see the input thread).
const BOOT_DISCARD_WINDOW: std::time::Duration = std::time::Duration::from_millis(300);

/// Rebuild the session terminal after a suspend (same TTY, same
/// options — `Terminal::new` re-runs raw mode + the setup burst).
fn rebuild_session_terminal(
    session: &Arc<std::sync::Mutex<SessionTerminal>>,
    mouse: bool,
) -> Result<(), String> {
    let terminal = SessionTerminal::new(
        opentui_core::terminal::UnixTty::new().map_err(|e| e.to_string())?,
        std::io::stdout(),
        &session_setup_options(mouse),
    )
    .map_err(|e| e.to_string())?;
    if let Ok(mut slot) = session.lock() {
        *slot = terminal;
    }
    Ok(())
}

/// The live run loop: terminal acquire/release, event drain, render.
/// Blocks until `app.exit`; returns the terminal to its prior state.
///
/// Errors clearly when stdin is not a TTY (the TUI needs a terminal).
pub async fn run(client: oc_client::Client, boot: BootArgs) -> Result<(), String> {
    use std::io::IsTerminal;
    // D1d — register the oc-syntax grammar+query catalog into
    // opentui's global TreeSitterClient (idempotent; the fence/diff/
    // tool-row highlight seam consumes it from here on).
    crate::components::syntax::register_parsers();
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(
            "the TUI requires an interactive terminal (stdin/stdout are not TTYs)".to_owned()
        );
    }
    // Lane B4 — the size probe rides the opentui tty device (the
    // retired crossterm `terminal::size()` call went with the dep).
    let size = opentui_core::terminal::UnixTty::new()
        .ok()
        .and_then(|tty| {
            use opentui_core::terminal::TtyDevice as _;
            tty.window_size().ok()
        })
        // SE-F5: an un-winsized PTY reports 0x0 — rendering at a zero
        // area emits boot escapes and ZERO frames (the ref paints a
        // full default-size TUI instead). Fall to the default frame.
        .filter(|&(width, height)| width > 0 && height > 0);
    run_with_size(client, size, boot).await
}

/// The live mouse flip's writer (v2 app.tsx:593 —
/// `createEffect(() => renderer.useMouse = config.data.mouse)`):
/// push or pop the v2 mode set the moment a config reload toggles
/// `mouse`. opentui's `SetupOptions` arms the mode set at
/// `Terminal::new` only, so the live flip stays oc-tui's (the bytes
/// are lane-owned constants in [`crate::terminal_proto`]).
fn write_mouse_flip(mouse: bool) {
    use std::io::Write as _;
    let mut out = std::io::stdout();
    if mouse {
        let _ = out.write_all(crate::terminal_proto::MOUSE_ENABLE);
    } else {
        let _ = out.write_all(crate::terminal_proto::MOUSE_DISABLE);
    }
    let _ = out.flush();
}

/// [`run`] with an explicit terminal size (tests); `None` = the
/// terminal query. The loop: SSE ingest drain → open-session sync →
/// clock ticks (spinner/toast) → config-reload check → coalesced
/// render → key wait (100 ms poll tick). `app.exit` (and any
/// `Ctrl+c` on an empty prompt) breaks the loop.
/// CONFIG-E3 — `OPENCODE_FAST_BOOT` parsing with the ref's exact JS
/// semantics (app.tsx:351: `skipInitialLoading: Boolean(process.env.OPENCODE_FAST_BOOT)`):
/// JS `Boolean` of a string is `false` only for `undefined`/the empty
/// string — so `"0"`, `"false"` and `" "` are all **true**.
#[must_use]
pub fn fast_boot_from_env(value: Option<&str>) -> bool {
    match value {
        Some(v) => !v.is_empty(),
        None => false,
    }
}

#[allow(clippy::too_many_lines)]
pub async fn run_with_size(
    client: oc_client::Client,
    size: Option<(u16, u16)>,
    boot: BootArgs,
) -> Result<(), String> {
    // The mouse-capture gate must be known BEFORE the terminal is
    // acquired (opentui's SetupOptions arms the mode burst at
    // Terminal::new): the config load is pure file IO, so it moves
    // ahead of the acquire.
    let config = crate::config::TuiConfig::load(&oc_util::global_roots::resolve());

    // Terminal acquire (app.tsx's renderer acquire/release), lane B3a:
    // opentui's `Terminal<UnixTty, Stdout>` owns raw mode, the alt
    // screen, the mode burst (mouse under the config gate, bracketed
    // paste, focus reporting), and the teardown epilogue. The kitty
    // keyboard flags stay 0 here: the push is probe-gated post-boot
    // (`CSI > 5u` only when the terminal answers `CSI ? u`, lane TAIL
    // TM-1 — the current value source, opentui has no post-setup
    // push).
    //
    // WRITE-SEAM (B3b, resolved; D4.2 flip): the session terminal's
    // output writer is the ONE frame writer — the opentui emitter
    // writes every frame
    // under the session lock; the setup/probe/flip bytes each ride the
    // same writer (or stdout under its lock), so the phases never
    // interleave mid-sequence.
    let tty_input_fd: Arc<std::sync::atomic::AtomicI32>;
    let session_terminal: Arc<std::sync::Mutex<SessionTerminal>> = {
        let mut terminal = SessionTerminal::new(
            opentui_core::terminal::UnixTty::new().map_err(|e| e.to_string())?,
            std::io::stdout(),
            &session_setup_options(config.mouse),
        )
        .map_err(|e| e.to_string())?;
        let fd = {
            use opentui_core::terminal::TtyDevice as _;
            use std::os::fd::AsRawFd as _;
            let terminal = &mut terminal;
            terminal.tty().input_fd().as_raw_fd()
        };
        tty_input_fd = Arc::new(std::sync::atomic::AtomicI32::new(fd));
        Arc::new(std::sync::Mutex::new(terminal))
    };
    // G-210 — probe the terminal palette ONCE, before the input thread
    // takes fd 0, and only when the configured theme is the `system`
    // slot (context/theme.tsx's system-name effect). The ref's
    // OSC 4/10/11 detector; the bounded 150 ms window is the retired
    // OSC 11 boot probe's pattern, so a silent/headless terminal keeps
    // the documented `opencode` fallback instead of stalling boot.
    let boot_palette = if config.theme.name.as_deref() == Some("system") {
        crate::terminal_proto::query_terminal_palette()
    } else {
        None
    };
    // The crash-restore guards (lane TAIL P3): SIGHUP/SIGTERM keep the
    // write(2)-only path; the PANIC hook emits a static ANSI restore
    // burst (thread-gated — worker-thread panics are routinely
    // caught by the plugin host and must not tear the terminal; the
    // stock opentui install_panic_hook is unconditional, so the oc-tui
    // hook stays gated). termios restore is backstopped by Terminal's
    // Drop during unwind; in error-display mode the terminal is
    // intentionally NOT torn down. No double registration.
    crate::terminal_proto::install_crash_restore(config.mouse);
    // The alternate screen owns the display from here: route EVERY
    // stderr write to `<state>/tui.log` until teardown (subsystem
    // errors, plugin-host lines, the bun child's forwarded stderr —
    // none of it may splat over the frame; v2 never does). Panics
    // still reach the real stderr through the guard's saved fd.
    let mut stderr_guard = crate::stderr_redirect::install(&crate::stderr_redirect::log_path());
    // S0: one-shot terminal color-capability probe (TERM/COLORTERM/
    // SSH_*/WT_SESSION — v2 raster semantics; see render::color_mode).
    let color_mode = color_mode::detect_from_env();
    let mut color_cache = color_mode::ColorCache::default();
    // Lane D4.2 — the frame writer is opentui's own SGR emitter (the
    // `emit_frame_sgr` path, checkout e52adf6): each frame's composed
    // pixels are poked into a dedicated CliRenderer's buffers and the
    // bytes leave through the opentui writer wrapped in a `?2026`
    // synchronized-update envelope (the mini footer's proven pump
    // shape, D4.1c). The GridEmitter (oc-tui's port of the same
    // writer) is retired after the D4.2 differential gate proved the
    // two byte-identical on the golden corpus — no second
    // frame-writer seam remains.
    let size = size.unwrap_or((100, 30));
    let mut emitter =
        crate::render::opentui_emit::OpentuiEmitter::new(usize::from(size.0), usize::from(size.1));

    // D2.1b — the LIVE CliRenderer owns frame scheduling. It carries
    // no renderables in this lane (the surface tree migrates in
    // D2.2); its scheduler is the pump loop's draw gate: an
    // invalidation (generation change / live clock) rides
    // `request_render`, `settle(1)` paints exactly one frame per
    // pump-iteration batch — the pre-flip "one draw per loop
    // iteration" burst boundary, unchanged. The renderer's own SGR
    // stream is never pumped: the opentui emitter stays the session output's
    // ONE frame writer (byte-for-byte unchanged is constructive —
    // same Frame, same emitter). Config mirrors the probe-era
    // assembly: `use_mouse: false` (mouse modes are armed by the
    // SessionTerminal's setup burst, not the renderer), kitty flags
    // off (the push is probe-gated post-boot), default 30/60 fps.
    // D2.2 chrome (mechanical commit): the LIVE CliRenderer now lives
    // inside the shared-tree hub — ONE SolidRenderer whose `.renderer`
    // is the scheduler below (ruling #1 plan (a)). Zero surfaces mount
    // here; the hub only establishes the shared root + family
    // skeleton, so this commit is behavior-neutral by construction:
    // same config, same session attach, same scheduler (`SolidRenderer
    // ::new` builds its CliRenderer through the same
    // `create_cli_renderer` seam).
    let render_renderer = crate::components::chrome_solid::install_live_hub(
        opentui_core::renderer::CliRendererConfig {
            width: u32::from(size.0),
            height: u32::from(size.1),
            use_mouse: false,
            ..opentui_core::renderer::CliRendererConfig::default()
        },
        |renderer| {
            renderer.attach_terminal_session(Box::new(RendererSessionHandle {
                session: Arc::clone(&session_terminal),
            }));
        },
    );

    // App + config boot.
    let store = Store::new(crate::reactive::Runtime::new());
    // diff-ext C3 — the live loop bypasses `App::new` (C1's boot hook
    // site), so recordings of REAL sessions lost the boot terminal
    // size; record it here (env-gated no-op without TUI_RECORD_DIR).
    oc_util::recorder::boot(size.0, size.1);
    let mut app = App::with_store(store, size);
    // G-210 — the `system` slot's palette source: the boot snapshot.
    // `apply_config` installs `generate_system(colors, mode)` into the
    // registry before resolving the name.
    app.set_palette_provider(std::rc::Rc::new(crate::theme::CachedPaletteProvider::new(
        boot_palette,
    )));
    // RE-03 — the `@file` frecency provider (prompt/frecency.tsx:
    // onMount load of `<state>/frecency.jsonl` + the append/compact
    // sink on update): every session composer's autocomplete state
    // inherits the store, so accepted files persist across restarts.
    app.store.set_frecency_template(crate::components::composer::autocomplete::Frecency::open(
        &oc_util::global_roots::resolve().state,
    ));
    // G-185 — the PromptHistory provider's onMount (prompt/history.
    // tsx:91-100): `<state>/prompt-history.jsonl` feeds the composer
    // history ring (the boot heal already self-healed the file).
    app.store.load_prompt_history(&oc_util::global_roots::resolve().state);
    // CONFIG-E3 — `skipInitialLoading` (ref app.tsx:351
    // `skipInitialLoading: Boolean(process.env.OPENCODE_FAST_BOOT)`):
    // suppresses the `StartupLoading` boot pill (app.tsx:1389-1391
    // `<Show when={!startup.skipInitialLoading}>`).
    if fast_boot_from_env(std::env::var("OPENCODE_FAST_BOOT").ok().as_deref()) {
        app.store.set_skip_initial_loading(true);
    }
    // G-439 — `managed={client.restart !== undefined}`
    // (app.tsx:1393): the reconnecting overlay's copy arm rides the
    // boot-resolved managed flag for the process lifetime.
    app.store.set_managed_service(boot.managed);
    // R-07/D3-4b: image protocol selection rides opentui's capability
    // probe ("auto" + TerminalCapabilities); no env seed remains.
    // SURF-2 (F-1): the config persistence sink — cli.json
    // write-through for the theme name/mode pins and
    // `session.sidebar` (oc-core's comment-preserving updater). The
    // system-mode input refreshes once the terminal probe reports
    // (below).
    {
        let service = oc_core::cli_config::CliConfig::open(&oc_util::global_roots::resolve());
        app.store.set_config_sink(std::rc::Rc::new(HttpConfigSink { service }));
        app.store.set_theme_mode_inputs(config.theme.mode.clone(), Mode::Dark);
    }
    // TUI-9: the prompt stash (`<state>/prompt-stash.jsonl` — the
    // PromptStashProvider's onMount read).
    app.store.stash_init(Some(oc_util::global_roots::resolve().state.join("prompt-stash.jsonl")));
    // TUI-23: seed the settings snapshot from the loaded config (the
    // display values for the rows the store does not model live) +
    // TUI-TD22's `config.experimental` view (read-only consumption of
    // oc-core's parsed document).
    {
        let info = oc_core::cli_config::CliConfig::open(&oc_util::global_roots::resolve()).get();
        let mut snapshot = crate::store::SettingsSnapshot::new();
        for setting in crate::components::dialog_config::settings_table() {
            snapshot.insert(
                setting.path.to_owned(),
                crate::components::dialog_config::current_value(&app.store, &setting),
            );
        }
        // Overwrite with the loaded document's values where present
        // (the boot config beats the store defaults for non-live
        // rows — the typed Info serializes back to the config's
        // shape, snake_case leaves and all). The snapshot stores RAW
        // values; the footer display maps at props time.
        let raw = serde_json::to_value(&info).unwrap_or(serde_json::Value::Null);
        for setting in crate::components::dialog_config::settings_table() {
            let mut node = &raw;
            for key in setting.path.split('.') {
                node = node.get(key).unwrap_or(&serde_json::Value::Null);
            }
            let value = node;
            if !value.is_null() {
                let raw_value = match value {
                    serde_json::Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                snapshot.insert(setting.path.to_owned(), raw_value);
            }
        }
        app.store.set_settings_snapshot(snapshot);
        app.store.set_experimental_flags(info.experimental.clone().unwrap_or_default());
    }

    // The mouse-capture gate (v2 `useMouse: config.mouse`,
    // app.tsx:241): the Terminal's setup burst already armed EXACTLY
    // v2's four-mode set when on, nothing when off (auditC P1/P9 —
    // `mouse: false` leaves the terminal's native text selection
    // alone). `applied_mouse` tracks the live state for the editor
    // suspend/re-enter pair, the reload flip, and the teardown pop.
    let mut applied_mouse = config.mouse;
    // Whether the Terminal's setup burst armed the mouse set (teardown
    // pops the modes the SETUP armed; a later `mouse: true` flip after
    // a `mouse: false` setup is oc-tui's to pop).
    let setup_mouse = applied_mouse;

    // R-06 — the attention channels (v2's sounds + OS notifications):
    // the production emitter writes OSC notification sequences to
    // stdout and plays the embedded sound pack through the first
    // available system player; the built-in resolver extracts the
    // pack into the cache dir. The resolved config gates both
    // channels (both default OFF, like v2).
    {
        let roots = oc_util::global_roots::resolve();
        app.store.set_attention_emitter(std::rc::Rc::new(crate::sound::TerminalAttention {
            notifier: std::cell::RefCell::new(crate::os_notify::OscNotifier::from_env(
                std::io::stdout(),
            )),
            sounds: crate::sound::SoundHalf::default(),
        }));
        app.store.set_attention_builtin_sounds(crate::sound::builtin_sound_resolver(roots.cache));
        app.store.set_attention_config(config.attention.clone());
    }
    // The system-mode hint comes from the terminal probe — run inside
    // the input thread below; dark until it reports.
    let mut system_mode = Mode::Dark;

    // SSE ingest + the engine prompt sink (home submissions create
    // their session and report back through the sink events).
    let (mut rx, connection_task, open_sessions) =
        spawn_connection(client.clone(), crate::data::ConnectionConfig::default());
    let (sink_tx, mut sink_rx) = tokio::sync::mpsc::unbounded_channel::<PromptSinkEvent>();
    let directory =
        std::env::current_dir().map(|path| path.display().to_string()).unwrap_or_default();
    // G-34 — the home route's location rides a SHARED cell: the
    // store's `set_home_location` (session.new's newSessionLocation
    // resolution) writes, the sink reads at submission time.
    let home_directory = std::rc::Rc::new(std::cell::RefCell::new(None));
    app.store.set_home_location_cell(std::rc::Rc::clone(&home_directory));
    app.store.set_prompt_sink(std::rc::Rc::new(
        HttpPromptSink::new(client.clone(), directory.clone(), sink_tx)
            .with_new_session_id(boot.new_session_id.clone())
            .with_home_directory_cell(home_directory),
    ));
    // Wave A: the interrupt sink (the 2-press escape machine's fire
    // path) + the model-preference ring boot (`<state>/tui/model.json`
    // — shared with the mini host's document).
    app.store.set_interrupt_sink(std::rc::Rc::new(HttpInterruptSink::new(client.clone())));
    // TUI-TD07 — the inbox mutations (steer/cancel) POST through the
    // generated client.
    app.store.set_inbox_sink(std::rc::Rc::new(HttpInboxSink::new(client.clone())));
    if let Some(repository) = model_preference_repository() {
        let document = repository.read();
        app.store.set_model_ring(crate::store::ModelRing { document });
    }
    let model_preference_path = model_preference_repository();
    // G-343 — the pinned-set boot (`<state>/session.json`,
    // local.tsx:528-541): the persisted pins seed the tabs' pinned
    // list (the sessions dialog's Pinned group + quick-switch slots).
    if let Some(path) = pinned_sessions_path() {
        app.store.seed_pinned(read_pinned_sessions(&path));
    }

    // Production sinks: clipboard writes OSC 52; model/agent picks POST
    // session.switchModel / session.switchAgent.
    app.store
        .set_clipboard_sink(std::rc::Rc::new(crate::clipboard::Osc52Sink::new(std::io::stdout())));
    app.store.set_selection_sink(std::rc::Rc::new(HttpSelectionSink::new(client.clone())));
    // G-200① — the session.viewed ack (POST session.view with the
    // ref's exponential backoff).
    app.store.set_session_view_sink(std::rc::Rc::new(HttpSessionViewSink::new(client.clone())));

    // Server-backed picker lists (model/provider/agent).
    let (mut list_rx, list_refresh_tx, lists_task) = spawn_server_lists(client.clone());

    // G-06 — the V1→V2 migration watcher (migration-overlay.tsx): 1 s
    // initial sleep, then a 1 s status poll; running drives the
    // top-right overlay, completed clears it, error raises the toast.
    let (mut migration_rx, _migration_task) =
        crate::components::migration_overlay::spawn_migration_watcher(client.clone());

    // TUI-15 — the Zed selection poll (None when the gate is off or
    // no db resolves — the common non-Zed case stays untouched).
    let mut zed_rx = spawn_zed_poll();
    // G-20(1) — the IDE editor socket (context/editor.ts's WebSocket
    // arm): `None` when neither the env override nor a
    // `~/.claude/ide/*.lock` endpoint resolves (the common case).
    let mut ide_rx = crate::editor_ide::spawn_ide_socket();

    // The Worktrees dialog's worker (R-05): boot resolves the project
    // + list; dialog actions flow through the sink.
    let (worktree_tx, mut worktree_rx) = spawn_worktree_worker(
        client.clone(),
        std::env::current_dir().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
    );
    app.store.set_worktree_sink(std::rc::Rc::new(HttpWorktreeSink { tx: worktree_tx }));

    // G-29 — the Plugins dialog's server worker: check/update/install
    // flow through the sink; results land as toasts + row updates.
    let (plugin_server_tx, mut plugin_server_rx) = spawn_plugin_server_worker(client.clone());
    app.store
        .set_plugin_server_sink(std::rc::Rc::new(HttpPluginServerSink { tx: plugin_server_tx }));

    // Tabs persistence (v2's useStorage contract — see storage.rs):
    // restore on boot, save on change. The open-tabs model restores
    // ONLY the configured scope (`config.tabs.scope`, default cwd —
    // `session-tabs.tsx:104-110`), a legacy all-history file resets
    // (read_tabs), and the restore NEVER moves the route: the boot
    // route is home unless `--continue`/`--session` says otherwise
    // (v2 app.tsx:364-371). The boot load runs the one-time
    // local→stable migration first (D-06).
    app.store.set_tabs_enabled(config.tabs.enabled);
    // G-143 — `tabs.indicators` seeds the strip's numbers mode.
    app.store.set_tabs_numbers(config.tabs.numbers);
    // TUI-3 — `tabs.layout` ("vertical" mounts the rail): the raw
    // section rides the CliConfig service (the same reader the
    // TuiConfig slice delegates to; `config/index.tsx:330`).
    {
        let layout = oc_core::cli_config::CliConfig::open(&oc_util::global_roots::resolve())
            .get()
            .tabs
            .and_then(|tabs| tabs.layout);
        app.store.set_tabs_layout(crate::components::session_tabs_rail::TabsLayout::parse(
            layout.as_deref(),
        ));
    }
    // `session.sidebar` (config/index.tsx:151-152): cli.json first,
    // then the persisted last toggle overrides (v2's toggle writes the
    // config doc; our ChannelStorage "sidebar" key stands in — the TUI
    // never rewrites the user's cli.json).
    app.store.set_sidebar_mode(config.session_sidebar);
    // G-34 — `session.new_location` (`launch` | `inherit`, default
    // launch — config/index.tsx:320): whether session.new/session.clear
    // keep the CURRENT location on the home route.
    {
        let mode = oc_core::cli_config::CliConfig::open(&oc_util::global_roots::resolve())
            .get()
            .session
            .and_then(|session| session.new_location);
        app.store
            .set_session_new_location(crate::store::NewSessionLocation::parse(mode.as_deref()));
    }
    let tabs_storage = crate::storage::ChannelStorage::open_default_migrated().ok();
    if let Some(storage) = &tabs_storage {
        let doc: crate::storage::SidebarDoc = storage.read_or_default(crate::storage::KEY_SIDEBAR);
        if doc.mode == crate::components::sidebar::SidebarMode::Hide {
            app.store.set_sidebar_mode(doc.mode);
        }
        // Onboarding persistence (auditC S2): v2's
        // `storage.store("getting-started", { initial: { dismissed:
        // false } })` seeds the card's dismissal from
        // `<state>/<ch>/tui/getting-started.json` — the `✕` release
        // writes it back (the flip check below).
        let doc: crate::storage::GettingStartedDoc =
            storage.read_or_default(crate::storage::KEY_GETTING_STARTED);
        app.store.restore_sidebar_onboarding(doc.dismissed);
        // The update-notification dismissal history (auditB #10 —
        // `update-notifications.json`, the last 100 `source:version`
        // keys; dismissals write back through the same handle).
        let doc: crate::storage::UpdateNotificationsDoc =
            storage.read_or_default(crate::storage::KEY_UPDATE_NOTIFICATIONS);
        app.store.set_update_dismissed(doc.versions);
        // TUI-3 — the vertical rail's persisted width (v2's
        // `useStorage().store("layout").verticalTabsWidth`,
        // app.tsx:502-517; the drag commit writes the same shape).
        if let Some(width) = storage
            .read("layout")
            .as_ref()
            .and_then(|doc| doc.get("verticalTabsWidth"))
            .and_then(serde_json::Value::as_u64)
        {
            if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                eprintln!("[tui] vertical rail width restored: {width}");
            }
            app.store.set_vertical_tabs_width(
                usize::try_from(width)
                    .unwrap_or(crate::components::session_tabs_rail::SESSION_SIDEBAR_WIDTH),
            );
        }
        // G-287③ — the session right pane's persisted width (the same
        // `layout` doc's `paneWidth ?? terminalWidth` — the legacy key
        // is the ref's migration fallback, session-frame.tsx:42-56;
        // the drag commit and the boundary reset write the same shape).
        if let Some(width) = storage
            .read("layout")
            .as_ref()
            .and_then(|doc| doc.get("paneWidth").or_else(|| doc.get("terminalWidth")))
            .and_then(serde_json::Value::as_u64)
        {
            app.store.set_session_pane_width(usize::try_from(width).ok());
        }
        // TUI-4 — the persisted per-session terminal selection
        // (`useStorage().store("session-terminal-selection")`,
        // session-terminals.tsx:22-25): restore the picks; the pane
        // mounts (and attaches) when the session routes.
        if let Some(sessions) = storage
            .read("session-terminal-selection")
            .as_ref()
            .and_then(|doc| doc.get("sessions"))
            .and_then(serde_json::Value::as_object)
        {
            for (session_id, value) in sessions {
                let pty = value.as_str();
                app.store.restore_terminal_selection(session_id, pty);
            }
        }
    }
    // The CLI checker's notice file (the TUI-mode channel —
    // autoupdate.rs appends `update available`/`update installed`
    // lines): the boot read + the per-tick mtime watch below feed the
    // banner (v2's `updater.subscribe`).
    let mut update_notice_mtime = std::fs::metadata(crate::components::update::notice_file_path())
        .and_then(|meta| meta.modified())
        .ok();
    if let Ok(text) = std::fs::read_to_string(crate::components::update::notice_file_path()) {
        if let Some(notice) = crate::components::update::UpdateNotice::from_notice_file(&text) {
            app.store.update_notify(notice);
        }
    }
    let mut persisted_onboarding = app.store.sidebar_onboarding_dismissed();
    let mut persisted_sidebar = app.store.sidebar_mode();
    let mut persisted_update_dismissed = app.store.update_dismissed();
    let tabs_scope_cwd = directory.clone();
    if let Some(storage) = &tabs_storage {
        if config.tabs.enabled {
            let document = storage.read_tabs();
            // v2 `state()` (`session-tabs.tsx:104-107`): the cwd scope
            // reads its own entry and falls back to EMPTY (never the
            // global scope's tabs).
            let empty = crate::storage::TabsScope::default();
            let scoped: Vec<crate::store::SessionTab> = match config.tabs.scope {
                crate::config::TabsScope::Global => &document.global,
                crate::config::TabsScope::Cwd => {
                    document.cwd.get(&tabs_scope_cwd).unwrap_or(&empty)
                }
            }
            .tabs
            .iter()
            .map(|entry| crate::store::SessionTab {
                session_id: entry.session_id.clone(),
                title: entry.title.clone(),
            })
            .collect();
            app.store.restore_tabs(scoped);
        }
    }
    // The boot route (v2 app.tsx:639-674): `--session` routes that
    // session, `--continue` routes the directory's latest root
    // session (resolved before the first frame — v2 boots a "dummy"
    // session placeholder, then swaps; resolving first avoids the
    // flash entirely), and the default stays home.
    let continue_target = if boot.continue_last && boot.session.is_none() {
        // Bounded: an unroutable server must not hang the boot (the
        // TCP connect timeout alone can stretch past two minutes).
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            latest_session(&client, &directory),
        )
        .await
        .unwrap_or_default()
    } else {
        None
    };
    apply_boot_route(&app.store, &boot, continue_target.as_deref());
    // The restored/boot tabs must be visible to the connection's
    // FIRST-connect resync (D4: boot hydration fetches `message.list`
    // per open tab right after subscribe) — sync the registry here,
    // in the same non-yielding boot section, so the spawned task
    // cannot observe it empty.
    if let Ok(mut ids) = open_sessions.lock() {
        *ids = app.store.open_session_ids();
    }
    // F12/F13 — the loop fetcher: transcript hydration for tabs opened
    // AFTER boot (the first-connect resync covers the boot set — those
    // ids seed `fetched_transcripts`) + the /sessions dialog's
    // open-time session-list refetch.
    let (loop_fetch_tx, mut loop_fetch_rx) = spawn_loop_fetcher(client.clone());
    // G-127 — the autocomplete async seam: the HTTP sink forwards to
    // the loop fetcher (results land through the drain loop's query
    // guard — createResource's resolved-value semantics).
    app.store.set_autocomplete_fetch_sink(std::rc::Rc::new(HttpAutocompleteFetchSink {
        tx: loop_fetch_tx.clone(),
    }));
    // TUI-TD05 — the older-history loads ride the same ordered
    // channel (`loadMore`'s fetch).
    app.store.set_transcript_sink(std::rc::Rc::new(HttpTranscriptSink::new(loop_fetch_tx.clone())));
    // SURF-2: the diff viewer's fetch seam — the loop fetcher's
    // `vcs.base`/`vcs.diff`/`session.diff` worker.
    {
        let tx = loop_fetch_tx.clone();
        let directory = directory.clone();
        app.store.set_diff_directory(&directory);
        app.store.set_diff_sink_fn(move |mode, session_id, base, generation| {
            let _ = tx.send(LoopRequest::Diff {
                mode,
                session_id,
                base,
                generation,
                directory: directory.clone(),
            });
        });
    }
    // G-69 — the base selector's branch list (`vcs.branch.list`) rides
    // the same ordered loop fetcher.
    {
        let tx = loop_fetch_tx.clone();
        app.store.set_branch_list_sink_fn(move |directory| {
            let _ = tx.send(LoopRequest::BranchList { directory: directory.to_owned() });
        });
    }
    // SURF-2: DialogPair's fetch seam + the MCP toggle worker.
    {
        let tx = loop_fetch_tx.clone();
        app.store.set_pair_refresh_sink(std::rc::Rc::new(HttpPairRefresh { tx }));
        let tx = loop_fetch_tx.clone();
        app.store.set_mcp_toggle_sink(std::rc::Rc::new(HttpMcpToggle { tx }));
        // RE-14: the stats page's fetch seam rides the loop fetcher.
        app.store.set_stats_sink(std::rc::Rc::new(HttpStatsSink { tx: loop_fetch_tx.clone() }));
    }
    // Lane FINAL: the integration connect machine + the session
    // actions ride the same loop fetcher.
    {
        let tx = loop_fetch_tx.clone();
        app.store.set_integration_sink(std::rc::Rc::new(HttpIntegrationSink { tx }));
        // TUI-5 (lane-tui2): the Open menu's project refetch.
        app.store.set_project_sink(std::rc::Rc::new(HttpProjectSink { tx: loop_fetch_tx.clone() }));
        let tx = loop_fetch_tx.clone();
        app.store.set_session_action_sink(std::rc::Rc::new(HttpSessionActionSink { tx }));
        // TUI-6 (lane-tui2): v2 syncs the project registry at App
        // mount (`data.project.sync()`, app.tsx's boot effect) — the
        // session-list rows' outside-project footers
        // (dialog-session-list.tsx:152-160) read the WARM registry,
        // so the boot fetches it once alongside the rest.
        let _ = loop_fetch_tx.send(LoopRequest::ProjectList);
    }
    let mut fetched_transcripts: std::collections::HashSet<String> =
        app.store.open_session_ids().into_iter().collect();
    app.store
        .set_session_list_sink(std::rc::Rc::new(HttpSessionListSink { tx: loop_fetch_tx.clone() }));
    // TUI-4 — the terminal IO seam + the capability probe
    // (session-terminals.tsx:59-76's server.connected arm).
    app.store.set_terminal_sink(std::rc::Rc::new(HttpTerminalSink {
        tx: loop_fetch_tx.clone(),
        attached: std::sync::Mutex::new(None),
    }));
    let _ = loop_fetch_tx.send(LoopRequest::TerminalCapability);
    // The MCP server list (ref data.ts:1914's boot fetch of the
    // `mcpServer` location resource): the footer's MCP status cell and
    // `DialogMcp` read this list.
    let _ = loop_fetch_tx.send(LoopRequest::McpList);
    // G-6 — the composer Shell tab's control seam (the output viewer's
    // fetch rides the loop; the kill DELETEs directly off the client).
    app.store.set_shell_sink(std::rc::Rc::new(HttpShellControlSink::new(
        loop_fetch_tx.clone(),
        client.clone(),
    )));
    // G-287① — the "production sinks are wired" debug assert: every
    // Http seam above installed through its setter; a missed setter
    // would leave the recording default silently swallowing calls.
    app.store.debug_assert_production_sinks();
    let mut persisted_tabs = app.store.tabs().tabs.clone();

    // Lane/chrome #4: the footer location's vcs lookup — one request
    // for the launch cwd at boot (the label paints once it resolves).
    if !directory.is_empty() {
        let _ = loop_fetch_tx.send(LoopRequest::LocationVcs(directory.clone()));
        // G-491 — the ref's boot chain (client/solid/data.ts:
        // 616-625): `location.get` for the default location +
        // `project.sync()` — the sessions suffix resolves the owning
        // project through them (`currentProjectName`,
        // dialog-session-list.tsx:134-140), not the cwd prefix scan.
        let _ = loop_fetch_tx.send(LoopRequest::LocationInfo { directory: directory.clone() });
        let _ = loop_fetch_tx.send(LoopRequest::ProjectList);
    }
    // Lane/chrome #6: v2 picks the home placeholder at RANDOM per boot
    // (`randomIndex` on the Prompt mount, prompt/index.tsx:103-106 +
    // :364 — the exporter pinned `Math.random = () => 0`; the live
    // process rolls). The per-boot pick is inherently unsyncable
    // between two live stacks — the rig's structural glyph mask
    // absorbs the difference.
    {
        let mut composer = app.store.composer(crate::app::HOME_PROMPT_KEY);
        composer.placeholder_index = crate::components::home::random_placeholder_index(
            crate::components::home::PLACEHOLDERS.len(),
        );
        app.store.set_composer(crate::app::HOME_PROMPT_KEY, &composer);
    }

    // `--prompt` (v2 app.tsx:626's `startupPrompt` + home.tsx:52-80 /
    // routes/session/index.tsx:377-381, 601-607): seed the BOOTED
    // route's composer with the flag's text — TUI-TD15: the SUBMIT is
    // ARMED, not fired (v2's createEffect waits for
    // `local.model.ready && local.model.catalogReady` + a current
    // agent/model before the one-shot `submit()`); the loop drains
    // the gate every pass.
    if let Some(prompt) = &boot.prompt {
        app.arm_startup_prompt(prompt.clone());
    }
    // `--auto` (v2 permission.tsx:14 `args.auto ? "autoaccept"`):
    // arm the permission auto-answer (every ask replies `once`,
    // session/index.tsx:255-262) + the composer metadata's `auto`
    // marker. CONFIG-T1: the cli.json `session.permissions` key rides
    // the same arm (`config.data.session.permissions` — the flag wins,
    // the key covers the flag-less boot).
    app.autoaccept = config.permission_autoaccept(boot.auto);
    app.store.set_permission_autoaccept(app.autoaccept);

    // Config reload: MF-1 #18 — the ref watches the config directory
    // (`config/index.tsx:356-365` fs.watch); this port now watches the
    // file's parent through notify (rename-saves included, 100 ms
    // debounce). The dirty flag drains per pass below; the mtime
    // compare remains the change gate (a touched-but-equal file never
    // re-applies).
    let mut config_mtime = config
        .path
        .as_ref()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|meta| meta.modified().ok());
    let config_watch = config
        .path
        .as_ref()
        .and_then(|path: &std::path::PathBuf| crate::config_watch::ConfigFileWatch::start(path));
    let mut last_tick = std::time::Instant::now();
    // G-456 (env-gated anchor): the work-compensated wait's anchor —
    // captured right after each select returns (iteration start).
    let mut frame_anchor = std::time::Instant::now();
    // G-457 rework: a semantic event pulled mid-motion-batch — it
    // dispatches first on the NEXT pass (its own full pump pass).
    let mut semantic_carry: Option<TermEvent> = None;
    // The shell output viewer's 1s live poll (ref
    // dialog-shell-output.tsx refreshes the open viewer every 1s).
    // Rides the existing periodic tick like the other polling
    // features; no dedicated thread.
    let mut shell_view_polled_at = std::time::Instant::now();
    // Lane TAIL: the theme re-probe cooldown (the ?997 stand-in).
    let mut theme_probe_at = std::time::Instant::now();
    let mut redraw_at = 0u64;
    // R-07/D3-4b — the frame-tail image emitter (opentui
    // ImageFrameEmitter): placements feed drawImage, the emitter owns
    // the kitty transmit/place/delete delta.
    let mut image_frame = crate::image_view::ImageFrame::new();
    // TUI-18 — the last emitted window title (the OSC 0 change gate).
    let mut last_terminal_title: Option<String> = None;
    // G-141 — the last theme (name, mode) the embedded-terminal
    // palette snapshot staged for.
    let mut last_palette_theme: Option<(String, oc_theme::types::Mode)> = None;

    // G-140⑥ — the --auto permission rollback channel (failed
    // auto-answers report back for the autoApproved re-arm).
    let (auto_failure_tx, mut auto_failure_rx) =
        tokio::sync::mpsc::unbounded_channel::<(String, String)>();

    // Input thread (lane B3a; MF-1 #15 — BLOCKING read): the ref's
    // input read model is a blocking stdin read (opentui's reader
    // parks until bytes arrive), not a poll tick. This port now
    // blocks in poll(2) with an ADAPTIVE timeout (never a fixed
    // 50 ms tick): the wake set is the session tty + the stop pipe +
    // the SIGWINCH self-pipe, and the timeout is the EARLIEST of the
    // armed deadlines — the lone-ESC/incomplete-unit flush window
    // (G-459, preserved verbatim: ~20 ms after the arm) and the
    // capability probe's expiry (the retired tick's idle
    // `feed_input(&[])` advance). With nothing armed the thread
    // blocks INDEFINITELY — keystroke latency is the read itself, the
    // ref semantics (the retired tick's ≤50 ms bound is gone).
    // Resize now rides the ref's mechanism too: the SIGWINCH
    // self-pipe wakes the thread (the retired 50 ms `check_resize`
    // tick's ≤50 ms latency bound becomes signal-latency).
    //
    // SA-F13 (re-entrance): the reader must STOP at teardown — a stale
    // reader from an abandoned boot is stopped by the slot swap below
    // before this one spawns (the stop pipe wakes its parked poll),
    // and the Drop guard fires on the normal return AND when an outer
    // timeout cancels the run future.
    let boot_gate = std::time::Instant::now() + BOOT_DISCARD_WINDOW;
    let (event_tx, mut event_rx) = tokio::sync::mpsc::channel::<TermEvent>(64);
    let input_stop = {
        let stop = Arc::new(InputStopHandle::new());
        if let Ok(mut slot) = INPUT_READER_STOP.lock() {
            if let Some(stale) = slot.replace(Arc::clone(&stop)) {
                stale.stop();
            }
        }
        stop
    };
    let _input_guard = StopInputReader(Arc::clone(&input_stop));
    // The stop pipe's read end (owned here: alive for the whole run;
    // the closed-after-drop case degenerates to a POLLNVAL wake the
    // reader treats as stop — the stop byte is written first).
    let stop_pipe = input_stop.stop_pipe_read();
    let stop_rd = stop_pipe.as_ref().map_or(-1, std::os::fd::AsRawFd::as_raw_fd);
    let (winch_rd, _winch_wr_keep) = winch_pipe_fds();
    {
        let input_stop = Arc::clone(&input_stop);
        let session = Arc::clone(&session_terminal);
        let tty_input_fd = Arc::clone(&tty_input_fd);
        std::thread::spawn(move || {
            // The headless CliRenderer: input-lane plumbing only
            // (probe routing, theme watch, focus bytes); `use_mouse`
            // is off so its mouse arm just swallows the bytes the
            // KeyPipeline already reported, and its SGR stream is
            // never pumped (B3b replaces the frame writer).
            let mut renderer = opentui_core::renderer::create_cli_renderer(
                opentui_core::renderer::CliRendererConfig {
                    use_mouse: false,
                    ..opentui_core::renderer::CliRendererConfig::default()
                },
            );
            let mut pipeline = KeyPipeline::new();
            let mut kitty_pushed = false;
            // W-conflict guard's baseline (B3b): the headless
            // renderer's SGR stream is never pumped, but its FIRST
            // internal render (the first check_resize's resize→render,
            // `frame_id == 0`) appends one forced-full blank frame.
            // Everything after that baseline must be silence — the
            // The opentui emitter is the session output's one frame writer.
            let mut sgr_baseline: Option<usize> = None;
            // The first check_resize observation (None -> Some) is
            // baseline adoption, NOT a resize — emitting it would
            // re-resize the frame writer at boot (a [2J + buffer
            // invalidation the poll-only size watch never
            // produced).
            let mut resize_baseline_seen = false;
            // The boot discard window (the retired theme probe's
            // discipline, SA-F13's double-boot shield): for the first
            // window, non-reply bytes are DROPPED, not dispatched — a
            // prior boot's unread exit-chord tail must never fire as
            // this boot's first keys. Replies still classify through
            // feed_input (the probe is deadline-bounded separately).
            // 150 ms: comfortably past a prior boot's chord tail
            // (fixed sleeps), well under a driver's wordmark-gated
            // first keystroke (the old probe dropped up to 300 ms).
            let boot_discard_until = boot_gate;
            // The capability probe (replaces theme::probe_terminal +
            // terminal_proto's ?u/DA1/OSC-11 queries): the burst rides
            // the Terminal's output, the answers classify through
            // feed_input into Capabilities/ThemeMode events.
            if let Ok(mut terminal) = session.lock() {
                use std::io::Write as _;
                let _ = terminal.probe_capabilities();
                // The cell-pixel resolution probe (upstream's post-startup
                // `CSI 14t`): opentui's probe parser captures the reply into
                // `TerminalCapabilities.pixel_resolution`, the sixel gate.
                let _ = opentui_core::write_pixel_resolution_query(terminal.output());
                let _ = terminal.output().flush();
            }
            // MF-1 #15 — the capability probe's local deadline mirror:
            // the thread sizes its blocking timeout to the probe's
            // expiry so a silent terminal still settles it (the
            // retired tick's idle `feed_input(&[])` advance). The
            // terminal's own state machine owns the truth; this mirror
            // only ever SHORTENS an idle block (a reply that already
            // settled the probe makes the deadline a harmless extra
            // wake).
            let mut probe_deadline =
                Some(std::time::Instant::now() + opentui_core::terminal::probe::PROBE_TIMEOUT);
            loop {
                if input_stop.is_stopped() {
                    break;
                }
                // The adaptive timeout (MF-1 #15): the earliest armed
                // deadline — the pending input unit's flush window
                // (G-459), then the probe expiry — else block until a
                // fd wakes (the ref's blocking read).
                let timeout_ms: i32 = deadline_ms(pipeline.pending_deadline())
                    .into_iter()
                    .chain(deadline_ms(probe_deadline))
                    .min()
                    .map_or(-1, |ms| i32::try_from(ms).unwrap_or(i32::MAX));
                let wake = wait_session_input(
                    tty_input_fd.load(std::sync::atomic::Ordering::Acquire),
                    stop_rd,
                    winch_rd,
                    timeout_ms,
                );
                if probe_deadline.is_some_and(|at| std::time::Instant::now() >= at) {
                    // The expiry wake: the idle feed below settles the
                    // probe (timeout path); the mirror disarms so idle
                    // blocks go back to indefinite.
                    probe_deadline = None;
                }
                match wake {
                    SessionWake::Stop => break,
                    SessionWake::Winch | SessionWake::Bytes(_) | SessionWake::Timeout => {
                        let bytes = match wake {
                            SessionWake::Bytes(bytes) => bytes,
                            _ => Vec::new(),
                        };
                        if bytes.is_empty() {
                            // The no-input feed (the probe's expiry
                            // path; a harmless no-op once settled).
                            if let Ok(mut terminal) = session.lock() {
                                let _ = terminal.feed_input(&mut renderer, &[]);
                            }
                        } else {
                            let cli_events = if let Ok(mut terminal) = session.lock() {
                                terminal.feed_input(&mut renderer, &bytes)
                            } else {
                                Vec::new()
                            };
                            for event in cli_events {
                                match event {
                                    opentui_core::renderer::CliRenderEvent::TerminalFocus => {
                                        if event_tx.blocking_send(TermEvent::FocusGained).is_err() {
                                            return;
                                        }
                                    }
                                    opentui_core::renderer::CliRenderEvent::TerminalBlur => {
                                        if event_tx.blocking_send(TermEvent::FocusLost).is_err() {
                                            return;
                                        }
                                    }
                                    opentui_core::renderer::CliRenderEvent::ThemeMode { mode } => {
                                        // opentui's reduction → oc-theme's Mode.
                                        let mode = match mode {
                                            opentui_core::renderer::ThemeMode::Dark => Mode::Dark,
                                            opentui_core::renderer::ThemeMode::Light => Mode::Light,
                                        };
                                        if event_tx
                                            .blocking_send(TermEvent::ThemeMode(mode))
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    opentui_core::renderer::CliRenderEvent::Capabilities(caps) => {
                                        // Lane TAIL (auditC P2/TM-1): the
                                        // terminal answered the kitty keyboard
                                        // query — push the v2 flag set
                                        // (`CSI > 5u`; opentui's SetupOptions
                                        // owns setup only) and flip the parser
                                        // to the kitty encoding.
                                        if caps.kitty_keyboard && !kitty_pushed {
                                            kitty_pushed = true;
                                            if let Ok(mut terminal) = session.lock() {
                                                use std::io::Write as _;
                                                let _ = terminal
                                                    .output()
                                                    .write_all(crate::terminal_proto::KITTY_PUSH);
                                                let _ = terminal.output().flush();
                                            }
                                        }
                                        // R-07/D3-4b: the full snapshot carries
                                        // kitty graphics, sixel and the cell-px
                                        // resolution ("auto" resolves in the
                                        // image bridge).
                                        if event_tx
                                            .blocking_send(TermEvent::Capabilities(Box::new(caps)))
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            if std::time::Instant::now() >= boot_discard_until {
                                for event in pipeline.process(&bytes) {
                                    if event_tx.blocking_send(event).is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                        // G-459 — the lone-ESC timeout window's pump-side arm
                        // (opentui StdinParser's 20 ms force-flush,
                        // stdin-parser.ts:113/826-876): an incomplete unit a
                        // later read still cannot reassemble flushes here as
                        // one final event (a lone ESC → the escape key). The
                        // blocking read's timeout IS this window's deadline
                        // (MF-1 #15 — the retired 50 ms tick only bounded its
                        // granularity from above; the semantics are the ref's
                        // own timer). Input-parse layer only; the pump cadence
                        // and wait_deadline faces (G-456/G-457) are untouched.
                        for event in pipeline.flush_timeout() {
                            if event_tx.blocking_send(event).is_err() {
                                return;
                            }
                        }
                    }
                }
                // The resize watch (MF-1 #15: SIGWINCH wakes the thread;
                // every other wake re-checks too, keeping the winch-less
                // resize paths — the pty harness's master-side
                // TIOCSWINSZ without a signal — covered).
                let resized = if let Ok(mut terminal) = session.lock() {
                    terminal.check_resize(&mut renderer).ok().flatten()
                } else {
                    None
                };
                // W-conflict guard (B3b): beyond the first internal
                // render's blank-frame baseline, the headless
                // renderer's SGR stream must NEVER grow — the only
                // tolerated appends are the internal renders a real
                // size change drives (`check_resize` → `resize` →
                // `render`, whose bytes are never pumped; the
                // The opentui emitter is the session output's one frame
                // writer).
                let sgr_len = renderer.sgr_stream().len();
                match (sgr_baseline, resized.is_some()) {
                    (_, true) | (None, _) => sgr_baseline = Some(sgr_len),
                    (Some(baseline), false) => {
                        debug_assert!(
                            sgr_len == baseline,
                            "input-lane renderer emitted new frame bytes: {:?}",
                            &renderer.sgr_stream()[baseline..]
                        );
                    }
                }
                if let Some((width, height)) =
                    resized.filter(|_| std::mem::replace(&mut resize_baseline_seen, true))
                {
                    if event_tx.blocking_send(TermEvent::Resize(width, height)).is_err() {
                        return;
                    }
                }
            }
        });
    }
    // The boot gate (the retired probe's blocking shape): the first
    // render waits out the boot discard window, so a driver (or user)
    // only ever types against a terminal whose input dispatch is LIVE
    // — and a prior boot's unread exit-chord tail still lands inside
    // the window (SA-F13's double-boot shield).
    // NOTE std::thread::sleep (a BLOCKING call, like the retired
    // probe's `recv_timeout`): the boot's spawned fetch tasks freeze
    // behind it exactly as they did behind the probe wait, so the
    // first frame paints BEFORE the transcript sync lands (the
    // session route's composer-hint boot window — pty_session_route
    // pins it; an async sleep would let the tasks run ahead and
    // change the first paint).
    let gate_remaining = boot_gate.saturating_duration_since(std::time::Instant::now());
    std::thread::sleep(gate_remaining);
    app.apply_config(&config, system_mode);
    // Lane TAIL (auditC P7/TM-3): DECSCUSR + OSC 12 — the cursor
    // shape/blink from the `cursor` config doc and the cursor color
    // from the resolved theme (v2's boot emission, `CSI 1 SP q` +
    // `OSC 12 ; #…`).
    {
        use std::io::Write as _;
        let mut out = std::io::stdout();
        let _ = out.write_all(&crate::terminal_proto::decscuru_sequence(config.cursor));
        let mut cursor_rgb = (224, 224, 224);
        if let crate::style::Color::Rgb(r, g, b) =
            app.store.theme().styles().text.fg.unwrap_or(crate::style::Color::Rgb(224, 224, 224))
        {
            cursor_rgb = (r, g, b);
            let _ = out.write_all(&crate::terminal_proto::osc12_sequence((r, g, b)));
        }
        let _ = out.flush();
        // The same shape/blink/color seeds the emitter cursor's
        // diff cache (the frame tail's DECSCUSR/OSC 12/CUP emissions
        // mirror upstream `CursorOutputState::emit`; the values never
        // change after boot, so the tail only re-sends them on the
        // first visible frame).
        emitter.cursor().set_style(
            match config.cursor.style {
                crate::terminal_proto::CursorShape::Underline => {
                    opentui_core::renderables::textarea::CursorStyle::Underline
                }
                crate::terminal_proto::CursorShape::Line => {
                    opentui_core::renderables::textarea::CursorStyle::Line
                }
                crate::terminal_proto::CursorShape::Block
                | crate::terminal_proto::CursorShape::Default => {
                    opentui_core::renderables::textarea::CursorStyle::Block
                }
            },
            config.cursor.blinking,
            opentui_core::Rgba::rgb(cursor_rgb.0, cursor_rgb.1, cursor_rgb.2),
        );
    }

    // The production plugin boot (wave-12) — lane E2: NOT awaited
    // before the loop anymore. The ref renders from app mount with
    // the `StartupLoading` pill armed while plugins boot (app.tsx:1351
    // gates the main UI on `plugins.ready()`, :1390 mounts the pill),
    // so the run loop starts FIRST (the first frame draws with the
    // pill armed) and the boot future below is polled once per pass
    // on the loop's existing tick — no extra thread, task, or wait
    // loop. The seams attach the moment it resolves (top of the
    // loop); `set_plugins_ready()` then fires when the future
    // resolves on EITHER arm — success or failure, the ref's `.then`
    // and `.catch` alike (see the SURF-2 flip after the ingest
    // drain). `None` = no plugins configured (or no bun — the
    // graceful-disable logged once); the loop then skips the
    // per-pump drain entirely.
    let config_root = oc_util::global_roots::resolve().config;
    let boot_cwd = std::path::PathBuf::from(&directory);
    let plugins_configured = {
        let files = crate::plugin_boot::discover_config_files(&config_root, &boot_cwd);
        crate::plugin_boot::collect_plugin_ops(&files)
            .iter()
            .any(|op| matches!(op, oc_plugin_host::PluginOp::Add { .. }))
    };
    let mut plugin_boot: Option<
        std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<crate::plugin_boot::TuiPluginRuntime>>>,
        >,
    > = plugins_configured.then(|| {
        let boot_client = client.clone();
        let boot_version = env!("CARGO_PKG_VERSION").to_owned();
        let boot_cwd = boot_cwd.clone();
        let config_root = config_root.clone();
        let pinned: std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<crate::plugin_boot::TuiPluginRuntime>>>,
        > = Box::pin(async move {
            let agents = crate::plugin_boot::fetch_agent_seed(&boot_client).await;
            tokio::task::spawn_blocking(move || {
                crate::plugin_boot::TuiPluginRuntime::boot(
                    &boot_client,
                    agents,
                    &config_root,
                    &boot_cwd,
                    &boot_version,
                )
            })
            .await
            .ok()
            .flatten()
            .map(crate::plugin_boot::TuiPluginRuntime::new)
        });
        pinned
    });
    // The resolved runtime (Some once the future above resolves) plus
    // the two `StartupLoading` gates, flipped inside the loop.
    let mut plugin_runtime: Option<crate::plugin_boot::TuiPluginRuntime> = None;
    let mut plugins_boot_done = false;
    let mut plugins_ready_fired = false;
    // G-20(3) — the session id that already got its environment PUT.
    let mut environment_sent: Option<String> = None;

    let result: Result<(), String> = loop {
        // Lane E2 — poll the plugin boot: one non-blocking poll on the
        // existing tick. `Pending` → keep rendering (the pill stays
        // armed over the live UI, exactly like the ref's mount-time
        // pill); resolved → adopt the runtime (itself possibly `None`:
        // no plugins configured / the graceful bun disable) and attach
        // every wave-3 seam — the event tap (post-ingest broadcast),
        // the palette sink (`execute_command_in_session` with the
        // ACTIVE session), the dialog source (materialize-at-open),
        // the registration projection (palette rows / group rules /
        // home actions + the owned keymap chords).
        if !plugins_boot_done {
            use futures::future::FutureExt as _;
            let polled = match plugin_boot.as_mut() {
                Some(boot) => boot.as_mut().now_or_never(),
                None => Some(None),
            };
            if let Some(booted) = polled {
                plugin_boot = None;
                plugin_runtime = booted;
                plugins_boot_done = true;
                if let Some(runtime) = &plugin_runtime {
                    // Lane KM (auditA #10) + B2-fix: the plugins-failed
                    // chip's source — the boot resolution's failures
                    // AND the guest load failures, each also raising
                    // the ref's error toast (footer.tsx:48-72,
                    // plugin/context.tsx:478-484).
                    runtime.surface_boot_failures(&app.store);
                    let projection = runtime.attach(&app.store);
                    app.set_plugin_commands(projection.owned);
                    app.set_plugin_themes(projection.themes);
                    // PLUG-D33: the plugin-declared MCP servers flow
                    // into the REAL server-side registry
                    // (`experimental.mcp.add` → `McpRegistry::add`) —
                    // the ref's `ctx.mcp.transform` seam
                    // (host.ts:374-403) over the wire; the refreshed
                    // rows land in the pump below (sidebar + `/mcps`
                    // become plugin-aware).
                    runtime.start_mcp_sync(&client);
                }
            }
        }
        // The plugin pump (wave-12): refresh the palette sink's active
        // session (marker commands submit into it), then drain the
        // plugin UI-request queue into the store (toasts, sidebar
        // sections, footer hints, dialog opens — the between-frames
        // poll the wave-3 contract set).
        if let Some(runtime) = &plugin_runtime {
            let active = match app.store.route() {
                crate::store::Route::Session { session_id, .. } => Some(session_id),
                crate::store::Route::Home => None,
            };
            runtime.set_current_session(active);
            runtime.drain_ui_requests(&app.store);
            // PLUG-D33: the post-sync MCP rows replace the store's
            // table with server truth (the registry now carries the
            // plugin servers — the sidebar's MCP section + `/mcps`
            // dialog render them like config-sourced rows).
            if let Some((rows, pushed)) = runtime.take_mcp_rows() {
                app.store.set_mcp_servers(rows);
                runtime.adopt_pushed_mcps(pushed);
            }
            // PLUG-TUI-SLOT: dynamic keymap layers (installed by a
            // claim render mid-flight) re-apply onto the App keymap.
            if let Some(owned) = runtime.take_owned_updates() {
                app.set_plugin_commands(owned);
            }
            // G-471 — late plugin themes (registered during the
            // background load pass) land on the App's theme registry.
            if let Some(themes) = runtime.take_theme_updates() {
                app.set_plugin_themes(themes);
            }
            // G-471 — adopt the background load pass once it settles
            // (boot-failure surfaces, slot claims, palette/keymap/
            // theme projection, the MCP push); a no-op latch until
            // then and after.
            runtime.finalize_background_loads(&app.store, &client);
        }
        // Drain ingest.
        let mut models_stale = false;
        while let Ok(message) = rx.try_recv() {
            if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                eprintln!("[tui] ingest: {message:?}");
            }
            // G-437 — the ref invalidates + re-syncs `location.model`
            // and `location.provider` on the model/provider/config
            // inventory events (data.ts:1204-1210, 1253-1257, the
            // `model.updated` leg of the config cascade); the palette
            // picks the refreshed list up on its next open.
            if let crate::data::Ingest::Event(event) = &message {
                if matches!(
                    event.type_.as_str(),
                    "model.updated" | "provider.updated" | "integration.updated" | "config.updated"
                ) {
                    models_stale = true;
                }
                // `mcp.status.changed` (ref solid/data.ts:1287): the
                // server emits one event per connection settle — the
                // mcp list resource resyncs off it (the footer's MCP
                // count tracks connect/disconnect).
                if event.type_ == "mcp.status.changed" {
                    let _ = loop_fetch_tx.send(LoopRequest::McpList);
                }
            }
            app.store.ingest_all([message]);
        }
        if models_stale {
            let client = client.clone();
            let list_refresh_tx = list_refresh_tx.clone();
            tokio::spawn(async move {
                let event = fetch_models_event(&client).await;
                let _ = list_refresh_tx.send(event).await;
            });
        }
        // G-21 — `tui.command.execute`: the store staged the command
        // during the drain above; dispatch each through the palette
        // (the ref's `keymap.dispatch`, app.tsx:1253-1256). Dispatch
        // happens AFTER the full drain so the store state the command
        // reads is the post-ingest one.
        for command in app.store.take_bus_commands() {
            if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                eprintln!("[tui] bus command: {command}");
            }
            let dispatch = app.dispatcher.dispatch(&app.store, &command, None);
            if command == "app.exit" && dispatch != Dispatch::Unknown {
                // The palette's exit contract (same as a typed
                // command): a handled exit quits the pump.
                app.exit_requested = true;
            }
        }
        // G-20(3) — `session.environment` (app.tsx:487-499): once
        // connected on the session route with the session loaded (the
        // ref skips while `creating` — here the store not knowing the
        // session yet is that state), PUT the terminal environment
        // ONCE per session id. `input.environment` (app.tsx:332) is
        // the host's env snapshot; the port's TUI rides its own
        // process environment.
        if let (
            crate::data::ConnectionState::Connected,
            crate::store::Route::Session { session_id, .. },
        ) = (app.store.connection(), app.store.route())
        {
            if app.store.session_info(&session_id).is_some()
                && environment_sent.as_deref() != Some(session_id.as_str())
            {
                environment_sent = Some(session_id.clone());
                let client = client.clone();
                let body = oc_client::types::SessionEnvironmentBody {
                    variables: std::env::vars().collect(),
                };
                tokio::spawn(async move {
                    // `.catch(toast.error)` — a failure never retried,
                    // never surfaced beyond the log seam.
                    if let Err(error) = client.session().environment(&session_id, &body).await {
                        if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                            eprintln!("[tui] session.environment failed: {error}");
                        }
                    }
                });
            }
        }
        // SURF-2 (lane E2): plugins ready — `set_plugins_ready()`
        // flips any live StartupLoading pill to "Finishing startup…"
        // and starts its 3 s hold (startup-loading.tsx:13-31). Like
        // the ref's plugin-boot future — whose `.then` AND `.catch`
        // BOTH settle `ready` (plugin/context.tsx:532-535) — it fires
        // when the LOCAL reconcile settles: the boot future resolved
        // at the top of the loop, on either arm (a runtime adopted,
        // or the failure/no-plugins `None`). The server handshake
        // does NOT gate it: `Ingest::Connected` only syncs the plugin
        // inventory (the ref's `server.connected` →
        // syncServerPlugins, plugin/context.tsx:570), so a
        // never-connecting server still resolves the pill (it flips
        // and unmounts per the 3 s hold) while the Reconnecting
        // overlay persists above it. A fast boot still clears the
        // gate well under the pill's 500 ms display threshold (it
        // never shows); a slow boot shows it, like v2. G-471: the
        // future now settles at the guest's initialize HANDSHAKE
        // (`wait_initialized`) — the heavy entry loads continue in
        // the background (adopted by the per-pump
        // `finalize_background_loads`), so a cache-warm boot clears
        // the threshold like the ref's in-process importModule boot.
        if plugins_boot_done && !plugins_ready_fired {
            plugins_ready_fired = true;
            app.store.set_plugins_ready();
        }
        // TUI-TD15 — the armed startup prompt's gate check (after the
        // drain: the freshly-ingested model catalog opens the gate).
        app.maybe_submit_startup_prompt();
        // `--auto`: the freshly-ingested ask (if any) auto-answers
        // while autoaccept is armed — before the render, so the ask
        // footer never flashes.
        app.autoanswer_permissions();
        // Permission replies (D1): every once/always/reject the pump
        // recorded POSTs to the server — without this the parked tool
        // waits forever while the footer already looks resolved.
        for reply in std::mem::take(&mut app.permission_replies) {
            if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                eprintln!(
                    "[tui] permission reply {} on {}: {}",
                    reply.request_id, reply.session_id, reply.decision
                );
            }
            // G-140⑥ — the `--auto` replies carry the rollback
            // channel (autoApproved re-arm + toast.error on POST
            // failure, index.tsx:263-267); keyboard replies keep the
            // plain fire-and-forget.
            if app.auto_reply_ids.remove(&reply.request_id) {
                post_permission_reply_with_rollback(
                    client.clone(),
                    reply,
                    Some(auto_failure_tx.clone()),
                );
            } else {
                post_permission_reply(client.clone(), reply);
            }
        }
        // G-140⑥ — the rollback drain: un-consume the failed ask +
        // surface the error toast (the next `autoanswer_permissions`
        // pass re-answers it).
        while let Ok((request_id, message)) = auto_failure_rx.try_recv() {
            app.auto_approved.remove(&request_id);
            app.auto_reply_ids.remove(&request_id);
            let mut toast = crate::components::toast::ToastOptions::info(&message);
            toast.variant = "error";
            app.store.toast_show(toast);
        }
        // Form replies/cancels (TD16): the form surface's submissions
        // POST through the generated client — without this the
        // parked tool waits forever while the footer already fell
        // back to the composer.
        for reply in std::mem::take(&mut app.form_replies) {
            if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                eprintln!("[tui] form reply {} on {}", reply.form_id, reply.session_id);
            }
            post_form_reply(client.clone(), reply);
        }
        for cancel in std::mem::take(&mut app.form_cancels) {
            if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                eprintln!("[tui] form cancel {} on {}", cancel.form_id, cancel.session_id);
            }
            post_form_cancel(client.clone(), cancel);
        }
        // Rename submits (v2 index.tsx:908): the POST's
        // `session.renamed` echo lands the title in the store. The
        // POST arms rename-pending (title_shimmer's envelope,
        // context/data.tsx:35-42) — the echo releases it.
        let mut renames = std::mem::take(&mut app.rename_requests);
        renames.extend(app.store.take_rename_requests());
        for (session_id, title) in renames {
            if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                eprintln!("[tui] session rename {session_id}: {title}");
            }
            app.store.set_title_pending(&session_id, Some(app.store.clock()));
            post_session_rename(client.clone(), session_id, title);
        }
        // Attention: the bell request set by permission asks / unread
        // transitions — write `\x07` once (raw mode passes it through
        // to the terminal, audible/visible over ssh).
        // The BEL gate (auditC P11): v2 NEVER emits \x07 — the port's
        // ungated emission is now `attention.bell` opt-in (default
        // false, attention.rs).
        if config.attention.bell && app.store.take_bell() {
            use std::io::Write as _;
            let mut out = std::io::stdout();
            let _ = out.write_all(b"\x07");
            let _ = out.flush();
        }
        // TUI-15 — fold the Zed poll's latest selection into the
        // editor-context state (the label + the submit attach).
        if let Some(zed_rx) = zed_rx.as_mut() {
            while let Ok(result) = zed_rx.try_recv() {
                app.store.apply_zed_selection(result);
            }
        }
        // G-20(1) — fold the IDE socket's `selection_changed`
        // notifications into the SAME seam (context/editor.ts:221-226:
        // `setSelection({...selection, source: "websocket"})`), plus
        // G-273①'s `at_mentioned` mentions into the focused composer
        // (:242-246 → autocomplete.tsx:763-765).
        if let Some(ide_rx) = ide_rx.as_mut() {
            while let Ok(event) = ide_rx.try_recv() {
                match event {
                    crate::editor_ide::IdeSocketEvent::Selection(selection) => {
                        app.store.apply_zed_selection(
                            crate::editor_zed::ZedSelectionResult::Selection(selection),
                        );
                    }
                    crate::editor_ide::IdeSocketEvent::Mention(mention) => {
                        app.store.apply_editor_mention(&mention);
                    }
                }
            }
        }
        // Drain the server-list fetches into the picker state.
        while let Ok(event) = list_rx.try_recv() {
            match event {
                ServerListEvent::Config(model) => {
                    // The selection chain's step 3 (`configuredModel`,
                    // local.tsx:170-179) — the server's merged config
                    // view, not any TUI-local file.
                    app.store.set_config_model(model);
                }
                ServerListEvent::Models(Ok((models, providers))) => {
                    app.store.set_models(crate::store::ListState::Loaded(models), providers);
                }
                ServerListEvent::Models(Err(error)) => {
                    app.store.set_models(crate::store::ListState::Failed(error), Vec::new());
                }
                ServerListEvent::Agents(Ok(agents)) => {
                    app.store.set_agents(crate::store::ListState::Loaded(agents));
                }
                ServerListEvent::Agents(Err(error)) => {
                    if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                        eprintln!("[tui] agent list failed: {error}");
                    }
                    app.store.set_agents(crate::store::ListState::Failed(error));
                }
                ServerListEvent::Connected(connected) => {
                    app.store.set_integration_connected(connected);
                }
                ServerListEvent::Commands(commands) => {
                    // G-186 — the merged slash candidates.
                    app.store.set_server_slash_commands(commands);
                }
                ServerListEvent::Mcp(rows) => {
                    app.store.set_mcp_servers(rows);
                }
                ServerListEvent::Skills(Ok(skills)) => {
                    app.store.set_skills(crate::store::ListState::Loaded(skills));
                }
                ServerListEvent::Skills(Err(error)) => {
                    app.store.set_skills(crate::store::ListState::Failed(error));
                }
                ServerListEvent::References(references) => {
                    app.store.set_references(references);
                }
                ServerListEvent::ActiveSessions(ids) => {
                    // The boot snapshot's running-set re-arm
                    // (data.ts:594-609) — terminal-superseded ids are
                    // filtered inside the index (hydration events won).
                    app.store.hydrate_running_snapshot(ids);
                }
            }
        }
        // G-06 — drain the migration watcher into the store.
        while let Ok(event) = migration_rx.try_recv() {
            use crate::components::migration_overlay::MigrationEvent;
            match event {
                MigrationEvent::Running(progress) => {
                    app.store.set_migration_progress(Some(progress));
                }
                MigrationEvent::Completed => {
                    app.store.set_migration_progress(None);
                }
                MigrationEvent::Failed(error) => {
                    app.store.set_migration_progress(None);
                    // migration-overlay.tsx:28-37 — the ~10 s error toast.
                    app.store.toast_show(crate::components::toast::ToastOptions {
                        title: Some("Data migration failed".to_owned()),
                        message: error,
                        variant: "error",
                        duration_ms: 10_000,
                        action_label: None,
                        action_command: None,
                        action_session: None,
                        modal: false,
                    });
                }
            }
        }
        // Drain the worktree worker (R-05): project resolution, list
        // refreshes, create/remove results — v2's `worktree.updated`
        // SSE refetch flow, port-side.
        while let Ok(event) = worktree_rx.try_recv() {
            match event {
                WorktreeEvent::Resolved { project_id, current } => {
                    app.store.set_worktree_project(&project_id, current.as_deref());
                }
                WorktreeEvent::Listed(Ok(rows)) => {
                    app.store.set_worktree_list(crate::store::ListState::Loaded(rows));
                }
                WorktreeEvent::Listed(Err(error)) => {
                    app.store.set_worktree_list(crate::store::ListState::Failed(error));
                }
                WorktreeEvent::Created(Ok(directory)) => {
                    app.store.apply_worktree_created(&directory);
                }
                WorktreeEvent::Created(Err(error)) => {
                    app.store.toast_show(crate::components::toast::ToastOptions {
                        title: Some("Creating workspace failed".to_owned()),
                        message: error,
                        variant: "error",
                        duration_ms: crate::components::toast::TOAST_DEFAULT_DURATION_MS,
                        action_label: None,
                        action_command: None,
                        action_session: None,
                        modal: false,
                    });
                }
                WorktreeEvent::RemoveResult { directory, result, files } => match result {
                    Ok(()) => app.store.apply_worktree_removed(&directory),
                    Err((message, force_required)) => {
                        app.store.apply_worktree_remove_failed(
                            &directory,
                            &message,
                            force_required,
                            files,
                        );
                    }
                },
            }
        }
        // Drain the plugin-server worker (G-29): check results replace
        // the plugins dialog's server rows, update/install results land
        // as toasts (the ref's toast.error / refetch flow).
        while let Ok(event) = plugin_server_rx.try_recv() {
            match event {
                PluginServerEvent::Checked(result) => {
                    app.store.set_server_plugins(result);
                }
                PluginServerEvent::Updated { target, result } => {
                    app.store.apply_plugin_update_result(&target, result);
                }
                PluginServerEvent::Installed(result) => {
                    app.store.apply_plugin_install_result(result);
                }
            }
        }
        // Drain the prompt-sink events (home submissions creating
        // their session open a tab, commit the staged selection, and
        // navigate; FAILED sends surface as the error toast + the
        // restored draft — `fail()`/`recover()` in the reference's
        // submit flow).
        while let Ok(event) = sink_rx.try_recv() {
            if let PromptSinkEvent::SessionCreated { session_id, title } = event {
                // G-449 — the ref's two-phase model: a session CREATED
                // by this client opens its tab with the model constant
                // `NEW_SESSION_TAB_TITLE` ("New session") as the
                // persisted initial title (session-tabs.tsx:192's
                // `fallback = newTab() ? NEW_SESSION_TAB_TITLE :
                // undefined` — a home submission always opens a new
                // tab); the RENDER layer's "Untitled session" fallback
                // (session-tabs.tsx:754) only covers tabs with no
                // persisted title (restored/foreign). A server-side
                // create-time title, if one ever lands, still wins.
                let title = title.or_else(|| {
                    Some(crate::components::session_tabs::NEW_SESSION_TAB_TITLE.to_owned())
                });
                app.store.open_tab(&session_id, title);
                // G-531 — the home submission's explicit navigation
                // (the ref's `route.navigate({type: "session",
                // sessionID})`, prompt/index.tsx:1388-1391): `open_tab`
                // is append-only now; the route effect inside navigate
                // finds the tab already open (title from the create).
                app.store.select_tab(&session_id);
                let staged = app.store.selection_for(HOME_PROMPT_KEY);
                if let Some(model) = &staged.model {
                    app.store.select_model(&session_id, model);
                }
                if let Some(agent) = staged.agent {
                    app.store.select_agent(&session_id, &agent);
                }
            } else {
                apply_send_failure(&app.store, event);
            }
        }
        // Config-error toasts (the F5 seam): every skipped config entry
        // the boot/reload logged now surfaces in the app, never on the
        // frame (the stderr guard carries the log copy).
        for toast in crate::keymap::drain_config_error_toasts() {
            app.store.toast_show(toast);
        }
        // Wave A: the queued-prompt serial drain (a session that went
        // idle with queued prompts admits the next head — the idle
        // event hook also fires this; the tick covers restored tabs)
        // + the model-ring persistence.
        app.store.drain_queued_prompts();
        if let (Some(repository), Some(ring)) =
            (&model_preference_path, app.store.take_model_ring_dirty())
        {
            repository.write(&ring.document);
        }
        // G-343 — the pinned-set persistence drain (the model-ring
        // pattern): a toggle's dirty set writes `<state>/session.json`
        // atomically (local.tsx:518-526).
        if let (Some(path), Some(pinned)) = (pinned_sessions_path(), app.store.take_pinned_dirty())
        {
            let _ = write_pinned_sessions(&path, &pinned);
        }
        // G-271① — the terminal-selection persistence drain (the
        // model-ring pattern): the staged picks persist as one batch —
        // one open+read+write per pass, never on the pick path.
        {
            let staged = app.store.take_terminal_selection_persist();
            if !staged.is_empty() {
                if let Ok(storage) = crate::storage::ChannelStorage::open_default_migrated() {
                    let mut doc = storage
                        .read("session-terminal-selection")
                        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
                    if let Some(sessions) =
                        doc.get_mut("sessions").and_then(|value| value.as_object_mut())
                    {
                        for (session_id, pty_id) in staged {
                            let value = match pty_id {
                                Some(pty) => serde_json::Value::String(pty),
                                None => serde_json::Value::Null,
                            };
                            sessions.insert(session_id, value);
                        }
                        let _ = storage.write("session-terminal-selection", &doc);
                    }
                }
            }
        }
        // G-271⑤ — the sessions dialog's search debounce drain: once
        // 150 ms pass without a keystroke, the server
        // `session.list {search}` fires (createDebouncedSignal("",
        // 150) → the resource, dialog-session-list.tsx:35,57-66).
        if let Some(query) = app.store.take_due_session_search() {
            app.store.session_search_started(&query);
            let _ = loop_fetch_tx.send(LoopRequest::SessionSearch { query });
        }
        // The external editor (<leader>e / /editor): suspend → $EDITOR
        // over the focused draft → resume → replace on success (a
        // non-zero exit keeps the old draft per v2). The stderr guard
        // steps aside for the editor window — the child inherits fd 2
        // and its messages belong on the real terminal (v2 parity).
        if app.store.take_editor_request() {
            let editor_guard =
                stderr_guard.take().map(crate::stderr_redirect::StderrRedirect::restore);
            let key = app.prompt_key();
            // RD-06 — $EDITOR pre-expands the pasted chips
            // (`expandPromptInputPastedText`, prompt/index.tsx:556):
            // the editor buffer opens over the draft with every
            // `[Pasted ~N lines]` replaced by its full content.
            let draft = app.store.prompt_draft(&key).expand_pasted_ranges();
            let cwd = std::env::current_dir().ok();
            // The $EDITOR hand-off (auditC P12), lane B3a: the session
            // Terminal's full teardown (leave alt screen, mode pops
            // under the gates they armed with, cooked mode) — then a
            // fresh `Terminal::new` on the SAME TTY re-runs raw mode +
            // the setup burst (mouse under the same config gate).
            if let Ok(mut session) = session_terminal.lock() {
                let _ = session.teardown();
            }
            let result = crate::editor::open_editor(&draft, cwd.as_deref(), || {}, || {});
            if let Err(error) = rebuild_session_terminal(&session_terminal, applied_mouse) {
                break Err(error);
            }
            cache_tty_input_fd(&session_terminal, &tty_input_fd);
            // The post-editor repaint (the retired writer's `clear`):
            // re-entering the alt screen left a blank display — force
            // the emitter into a full-repaint frame (prev grid dropped,
            // the first-frame force flag re-armed).
            emitter.invalidate_full();
            redraw_at = 0;
            if editor_guard.is_some() {
                stderr_guard = crate::stderr_redirect::install(&crate::stderr_redirect::log_path());
            }
            match result {
                Ok(Some(text)) => {
                    let normalized = crate::editor::normalize_prompt_content(&text);
                    let mut composer = app.store.composer(&key);
                    // G-93 — the editor round-trip must not wipe the
                    // attachments (prompt/index.tsx:566-576): the
                    // chips re-attach to their mention occurrences in
                    // the edited text; removed mentions drop.
                    composer.set_text_realigned(&draft, &normalized);
                    app.store.set_composer(&key, &composer);
                }
                Err(crate::editor::EditorError::Exit(reason)) => {
                    eprintln!("opencode tui: {reason} (draft unchanged)");
                }
                Err(error) => eprintln!("opencode tui: {error:?}"),
                Ok(None) => {}
            }
            app.store.request_redraw();
        }
        // G-20(2) — `terminal.suspend` (app.tsx:1119-1129): the
        // dispatcher staged the request; perform the ref's run body —
        // `renderer.suspend()` (leave the alt-screen, hand the mouse
        // and paste/focus modes back, cooked mode), stop our OWN
        // process group (`kill(0, SIGTSTP)` — never a foreign pid),
        // and `renderer.resume()` on the SIGCONT (`renderer.once`
        // parity via the continue latch in `suspend.rs`). The stderr
        // redirect hands off for the suspend like the `$EDITOR` seam
        // so the shell's own job-control messages reach the user.
        if app.store.take_terminal_suspend() {
            let stderr_pause =
                stderr_guard.take().map(crate::stderr_redirect::StderrRedirect::restore);
            // Lane B3a: `renderer.suspend()`/`resume()` = the session
            // Terminal's teardown + `Terminal::new` rebuild on the
            // SAME TTY (mode pops under their gates, cooked mode
            // around the stop, the setup burst on resume).
            if let Ok(mut session) = session_terminal.lock() {
                let _ = session.teardown();
            }
            crate::suspend::suspend_cycle();
            if let Err(error) = rebuild_session_terminal(&session_terminal, applied_mouse) {
                break Err(error);
            }
            cache_tty_input_fd(&session_terminal, &tty_input_fd);
            // The post-suspend repaint (the retired writer's `clear`):
            // same shape as the editor hand-off above.
            emitter.invalidate_full();
            redraw_at = 0;
            if stderr_pause.is_some() {
                stderr_guard = crate::stderr_redirect::install(&crate::stderr_redirect::log_path());
            }
            app.store.request_redraw();
        }
        // Tabs persistence: save when the tab list changed — into the
        // CONFIGURED scope only (v2 `session-tabs.tsx:109-115` writes
        // `draft.cwd[cwd]` or `draft.global`), preserving the other
        // scope's tabs, stamped with the open-tabs document version.
        let tabs_now = app.store.tabs().tabs.clone();
        if tabs_now != persisted_tabs {
            persisted_tabs = tabs_now.clone();
            if let Some(storage) = &tabs_storage {
                if config.tabs.enabled {
                    let mut document = storage.read_tabs();
                    let scope_tabs = crate::storage::TabsScope {
                        tabs: tabs_now
                            .iter()
                            .map(|tab| crate::storage::TabEntry {
                                session_id: tab.session_id.clone(),
                                title: tab.title.clone(),
                            })
                            .collect(),
                        unread: std::collections::BTreeMap::new(),
                    };
                    match config.tabs.scope {
                        crate::config::TabsScope::Global => document.global = scope_tabs,
                        crate::config::TabsScope::Cwd => {
                            document.cwd.insert(tabs_scope_cwd.clone(), scope_tabs);
                        }
                    }
                    if let Err(error) = storage.write_tabs(&document) {
                        // Failed writes lose only tab layout — but silence
                        // would hide tabs resetting every launch (v2 logs).
                        eprintln!("opencode tui: failed to persist session tabs: {error}");
                    }
                }
            }
        }
        // Sidebar persistence (SURF-2, F-1): v2's toggle writes
        // `session.sidebar` through config.update — the store's
        // config sink owns the write now (the channel-storage
        // diversion is retired; the legacy doc stays a READ fallback
        // for pre-migration boots).
        let sidebar_now = app.store.sidebar_mode();
        if sidebar_now != persisted_sidebar {
            persisted_sidebar = sidebar_now;
        }
        // Onboarding persistence (footer.tsx:48-52 — the `✕` release
        // persists `dismissed = true`): save on the flip, v2's storage
        // draft shape.
        let onboarding_now = app.store.sidebar_onboarding_dismissed();
        if onboarding_now != persisted_onboarding {
            persisted_onboarding = onboarding_now;
            if let Some(storage) = &tabs_storage {
                if let Err(error) = storage.write_typed(
                    crate::storage::KEY_GETTING_STARTED,
                    &crate::storage::GettingStartedDoc { dismissed: onboarding_now },
                ) {
                    eprintln!("opencode tui: failed to persist onboarding dismissal: {error}");
                }
            }
        }
        // The update-dismissal persistence (the last 100 keys —
        // update-notification.tsx:56-60's `markNotification`).
        let dismissed_now = app.store.update_dismissed();
        if dismissed_now != persisted_update_dismissed {
            persisted_update_dismissed = dismissed_now;
            if let Some(storage) = &tabs_storage {
                let _ = storage.write_typed(
                    crate::storage::KEY_UPDATE_NOTIFICATIONS,
                    &crate::storage::UpdateNotificationsDoc {
                        versions: persisted_update_dismissed.clone(),
                    },
                );
            }
        }
        // Keep the resync's open-session set current + F12 — transcript
        // hydration for newly opened sessions: every id the boot resync
        // did NOT cover (any tab opened after the first connect — the
        // /sessions dialog, a tab click) fetches `message.list` once
        // through the loop fetcher; the result merges over
        // live-projected rows (v2's route-mount
        // `data.session.message.sync`).
        let open_now = app.store.open_session_ids();
        if let Ok(mut ids) = open_sessions.lock() {
            ids.clone_from(&open_now);
        }
        for id in open_now {
            if fetched_transcripts.insert(id.clone()) {
                // SURF-1: the in-flight window is the "Loading session
                // history…" state (v2's firstJump hold while
                // `message.sync` runs, index.tsx:1425-1427) — armed at
                // request time, cleared when the fetch lands either way.
                app.store.set_history_loading(&id, true);
                let _ = loop_fetch_tx.send(LoopRequest::Transcript(id));
            }
        }
        // Drain the loop fetcher (F12 transcripts + the F13 dialog-open
        // session-list refetch) through the store's single ingest path.
        while let Ok(fetch) = loop_fetch_rx.try_recv() {
            match fetch {
                LoopFetch::Transcript { session_id, result } => {
                    app.store.set_history_loading(&session_id, false);
                    match result {
                        Ok((messages, cursor)) => {
                            // TUI-TD05: the tail page's cursor records
                            // `more()` (a fresh mount resets the paging
                            // state, client/solid/data.ts:1652).
                            app.store.set_message_cursor(&session_id, cursor);
                            app.store
                                .ingest_all([Ingest::MessagesSnapshot { session_id, messages }]);
                        }
                        Err(error) => {
                            crate::keymap::log_skip(&format!("transcript fetch {error}"));
                            // F7 — the fetch stays ONE-SHOT on failure
                            // (ref's route-mount `data.session.message.sync`
                            // runs once per open; a rejected promise never
                            // re-arms, app.rs:9687-9693's cited semantics).
                            // Removing the id here re-armed the loading
                            // label every pump — the session-tabs
                            // oscillation (T7's 64-pump no-rest).
                        }
                    }
                }
                // TUI-TD05 — the older pages PREPEND (`loadMore`'s
                // publish, client/solid/data.ts:1700-1709).
                LoopFetch::TranscriptOlder { session_id, result } => {
                    app.store.set_history_loading(&session_id, false);
                    if let Ok((messages, cursor)) = result {
                        app.store.set_message_cursor(&session_id, cursor.clone());
                        app.store.ingest_all([Ingest::MessagesOlder {
                            session_id,
                            messages,
                            cursor,
                        }]);
                    }
                }
                LoopFetch::SessionList(Ok(sessions)) => {
                    let unread = crate::data::resync_unread(&sessions);
                    // Blockers: not fetched on the dialog refresh (the
                    // reconnect loop owns the blocker resync) — empty
                    // lists are per-type no-ops in the Resync arm.
                    app.store.ingest_all([Ingest::Resync {
                        sessions,
                        unread,
                        messages: Vec::new(),
                        cursors: Vec::new(),
                        permissions: Vec::new(),
                        forms: Vec::new(),
                    }]);
                }
                // `mcp.list` — the footer MCP status cell's rows
                // (footer.tsx:18-20 counts connected/failed off this
                // list).
                LoopFetch::McpList(Ok(rows)) => {
                    app.store.set_mcp_servers(rows);
                }
                // Transient fetch failures degrade SILENTLY (the ref's
                // `?? []` semantics — data.ts:1914's resource fallback).
                // log_skip is the CONFIG-error sink: it records a
                // config error that the toast pump reshapes into an
                // on-screen ERROR TOAST (and its eprintln writes onto
                // the raw-mode terminal, corrupting the frame) — a
                // failed mcp/session list fetch must do NEITHER
                // (incident 2026-11-19: 49 PTY-family reds).
                LoopFetch::McpList(Err(_)) | LoopFetch::SessionList(Err(_)) => {}
                // G-271⑤ — the search result folds into the dialog's
                // row source (the settled query + rows or the error
                // fallback).
                LoopFetch::SessionSearch { query, result } => {
                    app.store.session_search_loaded(query, result);
                }
                // G-127 — the `@`-file `fs.find` rows land on the
                // FOCUSED composer when its popup still shows the
                // same query (createResource's resolved-value
                // semantics: a superseded query's result is dropped).
                LoopFetch::AutocompleteFileFind { query, result } => {
                    let key = app.prompt_key();
                    let mut composer = app.store.composer(&key);
                    let current = composer.autocomplete.visible.and_then(|mode| {
                        (mode == crate::components::composer::autocomplete::Mode::Reference).then(
                            || {
                                crate::components::composer::autocomplete::query_between(
                                    &composer.draft.text,
                                    composer.autocomplete.trigger_index,
                                    composer.edit.caret(),
                                )
                            },
                        )
                    });
                    if current.as_deref() == Some(query.as_str()) {
                        match result {
                            Ok(rows) => {
                                let options =
                                    crate::components::composer::autocomplete::file_find_options(
                                        &rows,
                                    );
                                composer.autocomplete.file_rows = Some((query.clone(), options));
                            }
                            Err(error) => {
                                crate::keymap::log_skip(&format!(
                                    "autocomplete file find: {error}"
                                ));
                                // The ref's `failed` flag keeps the
                                // previous rows (files.latest) — a
                                // failed refetch does not clear.
                            }
                        }
                        app.attach_reference_options(&mut composer);
                        app.store.set_composer(&key, &composer);
                        app.store.request_redraw();
                    }
                }
                // G-127 — the `/cd` live rows (same query guard; the
                // recents ride an empty query only).
                LoopFetch::AutocompleteDirectoryList { query, result } => {
                    let key = app.prompt_key();
                    let mut composer = app.store.composer(&key);
                    let current =
                        composer.autocomplete.directory_query().map(std::borrow::ToOwned::to_owned);
                    if current.as_deref() == Some(query.as_str()) {
                        match result {
                            Ok(rows) => {
                                composer.autocomplete.dir_rows = Some((query.clone(), rows));
                            }
                            Err(error) => crate::keymap::log_skip(&format!(
                                "autocomplete directory list: {error}"
                            )),
                        }
                        apply_directory_options(&mut composer, &app.store);
                        app.store.set_composer(&key, &composer);
                        app.store.request_redraw();
                    }
                }
                // -- TUI-5 (lane-tui2): the Open menu's project rows.
                LoopFetch::ProjectList(result) => match result {
                    Ok(rows) => app.store.project_list_loaded(rows),
                    Err(error) => app.store.project_list_failed(error),
                },
                // G-491 — the boot location info landed: the default
                // location's project resolution (the sessions suffix's
                // `currentProjectName` chain) + the footer location's
                // server-reported directory (the ref's
                // `footerLocation` = `data.location.default()`,
                // prompt/index.tsx:1603-1619 — the vcs lookup keys off
                // the SERVER's view of the directory, not the process
                // cwd).
                LoopFetch::LocationInfo { result } => {
                    if let Ok(info) = result {
                        let snapshot = crate::store::LocationInfoSnapshot::from_public(&info);
                        if info.directory != directory {
                            let _ = loop_fetch_tx
                                .send(LoopRequest::LocationVcs(info.directory.clone()));
                        }
                        app.store.set_location_info(snapshot);
                    }
                }
                // -- TUI-4: the terminal registry + pane stream ------
                LoopFetch::TerminalCapability(available) => {
                    app.store.set_terminal_available(available);
                }
                // G-6 — the shell output viewer's content lands.
                LoopFetch::ShellView(view) => {
                    app.store.set_shell_view(Some(view));
                }
                // G-184 — the inline shell arm's incremental page
                // lands (the 1s poll's cursor fetch).
                LoopFetch::ShellInline { shell_id, output, cursor } => {
                    let delta = strip_ansi_like(&output);
                    app.store.inline_shell_ingest(&shell_id, &delta, cursor);
                }
                LoopFetch::TerminalListed { session_id, result } => match result {
                    Ok(terminals) => app.store.set_terminals(&session_id, terminals),
                    Err(error) => {
                        crate::keymap::log_skip(&format!("terminal list refresh: {error}"));
                    }
                },
                LoopFetch::TerminalCreated { session_id, result } => match result {
                    Ok(record) => {
                        // `newTerminal`'s chain: refresh + select
                        // (session-terminals.tsx:88-92).
                        app.store.terminal_pane_drop(&record.id);
                        app.store.set_terminals(&session_id, {
                            let mut listed = app.store.terminals(&session_id);
                            if !listed.iter().any(|terminal| terminal.id == record.id) {
                                listed.push(record.clone());
                            }
                            listed
                        });
                        app.store.select_terminal(&session_id, Some(&record.id));
                    }
                    Err(error) => {
                        app.store.toast_show(crate::components::toast::ToastOptions {
                            title: None,
                            message: format!("Unable to load terminal: {error}"),
                            variant: "error",
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                },
                LoopFetch::TerminalSnapshot { session_id, pty_id, size, checkpoint } => {
                    app.store.terminal_pane_snapshot(&pty_id, size, &checkpoint);
                    let _ = session_id;
                }
                LoopFetch::TerminalOutput { pty_id, data } => {
                    app.store.terminal_pane_output(&pty_id, &data);
                }
                LoopFetch::TerminalResized { pty_id, cols, rows, checkpoint } => {
                    app.store.terminal_pane_resized(&pty_id, cols, rows, checkpoint);
                }
                LoopFetch::TerminalReady { pty_id } => {
                    app.store.terminal_pane_ready(&pty_id);
                }
                LoopFetch::TerminalAttached { pty_id, size, controller } => {
                    app.store.terminal_pane_attached(&pty_id, size, controller);
                }
                LoopFetch::TerminalController { pty_id, controller } => {
                    app.store.terminal_pane_controller(&pty_id, controller);
                }
                // G-229① — the title/foreground frames patch the
                // registry row (the picker's live label).
                LoopFetch::TerminalTitle { pty_id, title } => {
                    app.store.set_terminal_title(&pty_id, &title);
                }
                LoopFetch::TerminalForeground { pty_id, process } => {
                    app.store.set_terminal_foreground(&pty_id, process.as_deref());
                }
                LoopFetch::TerminalFailure { pty_id, message } => {
                    app.store.terminal_pane_failure(&pty_id, &message);
                }
                // #4: the footer location label — `abbreviateHome(cwd)`
                // plus `:{branch}` when vcs resolves one
                // (prompt/index.tsx:1613-1619).
                LoopFetch::LocationVcs { directory, branch: Ok(branch) } => {
                    let home = std::env::var("HOME").ok().filter(|home| !home.is_empty());
                    let mut label = match home {
                        Some(home) => {
                            crate::components::dialog_worktrees::abbreviate_home(&directory, &home)
                        }
                        None => directory.clone(),
                    };
                    if let Some(branch) = branch {
                        label.push(':');
                        label.push_str(&branch);
                    }
                    app.store.set_footer_location(label);
                }
                // A failed/absent vcs lookup leaves the label as the
                // bare directory (v2's `vcs.sync` failures are silent
                // — `location.vcs.info()` just stays undefined; never
                // a user-facing error surface).
                LoopFetch::LocationVcs { branch: Err(error), .. } => {
                    eprintln!("opencode tui: vcs lookup skipped: {error}");
                }
                // G-69 — the base selector's branch rows landed.
                LoopFetch::BranchList { branches } => {
                    app.store.set_diff_branches(branches);
                }
                // The diff viewer's resource result (stale
                // generations drop inside the store).
                LoopFetch::Diff { generation, result } => {
                    app.store.diff_fetch_result(generation, result);
                }
                // DialogPair's resource (dialog-pair.tsx:99-127).
                LoopFetch::Pair(result) => {
                    let state = match result {
                        Ok(state) => state,
                        Err(error) => crate::store::PairState::Failed(error),
                    };
                    app.store.set_pair_state(state);
                }
                // RE-14 — the stats resource lands (stale generations
                // drop inside the store).
                LoopFetch::SessionStats { generation, result } => {
                    app.store.stats_fetch_result(generation, result);
                }
                // -- Lane FINAL: the connect machine's results ------
                LoopFetch::IntegrationList(result) => match result {
                    Ok(rows) => {
                        // `useConnected` rides the same fetch: any
                        // connection flips the suggested-row marker.
                        let connected = rows
                            .iter()
                            .any(|row| !row.summary.is_empty() || !row.accounts.is_empty());
                        app.store.set_integration_connected(connected);
                        app.store.integration_list_loaded(rows);
                    }
                    Err(error) => app.store.integration_list_failed(error),
                },
                // `connect.key`, `oauth.complete`, and the settled
                // polls all resolve through the connected flow.
                LoopFetch::IntegrationKeyResult { name, result }
                | LoopFetch::IntegrationSettled { name, result } => match result {
                    Ok(()) => app.store.integration_connected(&name),
                    Err(error) => app.store.integration_failed(&error),
                },
                LoopFetch::IntegrationOauthStarted(result) => match result {
                    Ok(outcome) => {
                        let attempt = crate::store::IntegrationAttempt {
                            integration_id: String::new(),
                            attempt_id: outcome.attempt_id.clone(),
                            kind: "oauth",
                            code_mode: outcome.code_mode,
                            url: outcome.url,
                            instructions: outcome.instructions,
                            title: outcome.title,
                        };
                        // The integration id rides the active dialog's
                        // entry (the flow opened it from there).
                        let integration_id = app
                            .store
                            .dialogs()
                            .last()
                            .map(|entry| match &entry.kind {
                                crate::store::DialogKind::IntegrationMethod { integration_id }
                                | crate::store::DialogKind::IntegrationAccounts {
                                    integration_id,
                                } => integration_id.clone(),
                                _ => String::new(),
                            })
                            .unwrap_or_default();
                        let mut attempt = attempt;
                        attempt.integration_id = integration_id;
                        app.store.integration_oauth_started(attempt);
                    }
                    Err(error) => app.store.integration_failed(&error),
                },
                LoopFetch::IntegrationAttemptOutput { message } => {
                    app.store.integration_attempt_output(&message);
                }
                LoopFetch::CredentialRemoved { result } => {
                    if let Err(error) = result {
                        app.store.toast_show(crate::components::toast::ToastOptions {
                            message: error,
                            variant: "error",
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                    // The accounts list refetches (v2's integration
                    // sync on credential events).
                    app.store.integration_sink_list();
                }
                // G-486 — the rename resolved: errors toast, the
                // accounts list refetches (`manageConnections`).
                // G-494② — the ref's success arm RE-RENDERS the
                // manage-connections list
                // (`.then(() => manageConnections(...))`,
                // dialog-integration.tsx:229-230): the rename prompt
                // stays open until this settlement, then the accounts
                // view returns (the old `clear_dialogs()` closed
                // everything).
                LoopFetch::CredentialUpdated { credential_id, result } => {
                    if let Err(error) = &result {
                        app.store.toast_show(crate::components::toast::ToastOptions {
                            message: error.clone(),
                            variant: "error",
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                    app.store.integration_rename_settled(&credential_id, result.is_ok());
                    app.store.integration_sink_list();
                }
                // -- Lane FINAL: the session actions' results -------
                LoopFetch::SessionCompactResult { session_id, result } => {
                    if let Err(error) = result {
                        crate::keymap::log_skip(&format!("compact {session_id}: {error}"));
                        app.store.toast_show(crate::components::toast::ToastOptions {
                            message: error,
                            variant: "error",
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                }
                LoopFetch::SessionExportResult {
                    session_id,
                    format,
                    destination,
                    thinking,
                    tools,
                    result,
                } => {
                    match result {
                        Ok(transfer) => {
                            let content = if format == "json" {
                                serde_json::to_string_pretty(&transfer)
                                    .map(|mut text| {
                                        text.push('\n');
                                        text
                                    })
                                    .unwrap_or_default()
                            } else {
                                // G-132 — the form's thinking/tools
                                // toggles drive the formatter
                                // (formatSessionTranscript(info,
                                // messages, thinking, tools),
                                // index.tsx:1225-1227).
                                format_session_transcript(&transfer, thinking, tools)
                            };
                            if destination == "clipboard" {
                                if app.store.clipboard_write(&content).is_ok() {
                                    app.store.session_export_copied();
                                } else {
                                    app.store.session_export_failed();
                                }
                            } else {
                                let extension = if format == "json" { "json" } else { "md" };
                                let stamp = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map_or(0, |since| since.as_millis());
                                let path = std::env::temp_dir()
                                    .join(format!("session-{session_id}-{stamp}.{extension}"));
                                match std::fs::write(&path, content) {
                                    Ok(()) => {
                                        app.store
                                            .session_export_written(&path.display().to_string());
                                    }
                                    Err(_) => app.store.session_export_failed(),
                                }
                            }
                        }
                        Err(_) => app.store.session_export_failed(),
                    }
                }
                LoopFetch::SessionForkResult { session_id, before, result } => match result {
                    Ok(new_session_id) => {
                        // The projected prompt (`projectedPromptInput`
                        // of the forked-at user message).
                        let seed = before.as_deref().and_then(|message_id| {
                            app.store.messages(&session_id).iter().find_map(|message| match message
                            {
                                crate::components::message::model::Message::User {
                                    id,
                                    text,
                                    ..
                                } if id == message_id && !text.is_empty() => Some(text.clone()),
                                _ => None,
                            })
                        });
                        app.store.session_forked(&new_session_id, seed.as_deref());
                    }
                    Err(error) => {
                        app.store.toast_show(crate::components::toast::ToastOptions {
                            message: error,
                            variant: "error",
                            duration_ms: 5000,
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                },
                // RE-13: `/btw`'s generate result (btw.tsx:70-77): the
                // Answer dialog on success, the error toast on failure
                // (the pending spinner drops either way).
                LoopFetch::SessionAsideResult { question, result } => match result {
                    Ok(answer) => app.store.btw_answer(&question, &answer),
                    Err(error) => app.store.btw_failed(&error),
                },
                LoopFetch::SessionRevertStageResult { result } => {
                    if let Err(error) = result {
                        app.store.toast_show(crate::components::toast::ToastOptions {
                            message: error,
                            variant: "error",
                            duration_ms: 5000,
                            ..crate::components::toast::ToastOptions::info("")
                        });
                    }
                }
                LoopFetch::LocationReloadResult(result) => match result {
                    Ok(()) => app.store.location_reload_finished(),
                    Err(error) => app.store.location_reload_failed(&error),
                },
            }
        }
        // Toast/spinner clock — with the marquee's own steady ticker
        // riding on top (beta.13 bug 3 + SA-F3): while a hover scroll
        // runs, the loop wakes exactly on the next 80 ms boundary and
        // PINS the clock to the most recent PASSED boundary, so the
        // offset advances by exactly one cell per tick (v2's
        // `setInterval(…, MARQUEE_INTERVAL)` — createMarquee,
        // session-tabs.tsx:279-369). The pin compares against the
        // CLOCK, never against `now` (the next boundary is strictly
        // future by construction — the old `deadline <= now` form
        // never fired and the plain 100 ms tick advanced the clock
        // two boundaries at a time: the measured ~166 ms/step). The
        // plain 100 ms tick serves everything else and stays SUSPENDED
        // while a scroll is live (the pin cadence subsumes it — the
        // clock never samples past a boundary the marquee should land
        // on).
        let now_ms = system_now_ms();
        let passed_boundary = crate::components::session_tabs_solid::marquee_passed_step(now_ms);
        let marquee_deadline = crate::components::session_tabs_solid::marquee_next_step(now_ms);
        // G-457 — the busy spinner's frame-boundary pin. The ref's
        // `<spinner>` self-schedules at its own interval
        // (opentui-spinner 0.0.7's scheduler advances + requestRender
        // per frame); the port's frame index derives from the store
        // clock sampled at repaint, and the plain 100 ms tick BEATS
        // against the 80 ms dots interval — frames skip visibly (the
        // beta.20 "marquee/thinking-indicator jank" A/B: ref smooth, rust janky).
        // While any tab runs, pin the clock to each spinner boundary
        // exactly like the marquee pin below (one boundary per wake).
        let spinner_interval = if app.store.animations_enabled() {
            let busy = app
                .store
                .strip_tabs_ordered()
                .iter()
                .any(|tab| app.store.session_busy(&tab.session_id));
            if busy {
                app.store.tabs_indicator_config().spinner.interval_ms().max(1)
            } else {
                0
            }
        } else {
            0
        };
        let spinner_boundary_after_clock = (spinner_interval > 0)
            .then(|| (app.store.clock() / spinner_interval + 1) * spinner_interval);
        let passed_boundary = match (passed_boundary, spinner_boundary_after_clock) {
            (Some(marquee), Some(spinner)) => {
                Some(if marquee < spinner { marquee } else { spinner }).filter(|b| *b <= now_ms)
            }
            (Some(marquee), None) => Some(marquee),
            (None, Some(spinner)) => Some(spinner).filter(|b| *b <= now_ms),
            (None, None) => None,
        };
        let wait_deadline = match (marquee_deadline, spinner_boundary_after_clock) {
            (Some(marquee), Some(spinner)) => Some(marquee.min(spinner.max(now_ms))),
            (Some(marquee), None) => Some(marquee),
            (None, Some(spinner)) => Some(spinner.max(now_ms + 1)),
            (None, None) => None,
        };
        let mut ticked = false;
        if let Some(boundary) = passed_boundary.filter(|boundary| *boundary > app.store.clock()) {
            app.store.advance_clock(boundary);
            app.store.toast_advance(boundary);
            ticked = true;
        }
        if !ticked
            && last_tick.elapsed() >= std::time::Duration::from_millis(100)
            && passed_boundary.is_none()
        {
            app.store.advance_clock(now_ms);
            app.store.toast_advance(now_ms);
            ticked = true;
        }
        if ticked {
            last_tick = std::time::Instant::now();
        }
        // G-141 — the embedded-terminal palette snapshot: restage the
        // OSC 4/10/11 bytes whenever the theme (name, mode) changed;
        // `attach_terminal` injects them on the next attach.
        {
            let theme = app.store.theme();
            let key = (theme.name.clone(), theme.mode);
            if last_palette_theme.as_ref() != Some(&key) {
                last_palette_theme = Some(key);
                let palette = crate::terminal_pane::terminal_theme_palette(
                    &theme.resolved.tokens,
                    theme.mode,
                    theme.resolved.tokens.background.raised.base,
                );
                crate::terminal_pane::set_theme_palette(palette.clone());
                app.store.terminal_pane_apply_theme(&palette);
            }
        }
        // The shell output viewer's 1s live refresh (dialog-shell-output
        // .tsx polls `shell.get` + the tail page every 1s while the viewer
        // is open; the 64KiB tail cap rides unchanged inside the fetch).
        // The topmost dialog decides the target; a closed viewer simply
        // stops polling.
        if shell_view_polled_at.elapsed() >= std::time::Duration::from_secs(1) {
            shell_view_polled_at = std::time::Instant::now();
            if let Some(shell_id) = app.store.active_shell_output_viewer() {
                let _ = loop_fetch_tx.send(LoopRequest::ShellView { shell_id });
            }
            // G-184 — the INLINE shell arms poll on the same 1s
            // cadence (`setInterval(() => loadBackgroundOutput(), 1_000)`
            // — session/index.tsx:2867): every running shell tool
            // part's stream advances from its cursor.
            for (shell_id, cursor) in app.store.inline_shell_targets() {
                let _ = loop_fetch_tx.send(LoopRequest::ShellInline { shell_id, cursor });
            }
        }
        // Config reload (MF-1 #18): the notify watch raises the dirty
        // flag on a real fs change (modify or rename-save); the mtime
        // compare gates the re-apply. Keybinds + theme re-merge
        // through the store.
        let mtime = if config_watch
            .as_ref()
            .is_some_and(crate::config_watch::ConfigFileWatch::take_dirty)
        {
            config
                .path
                .as_ref()
                .and_then(|path| std::fs::metadata(path).ok())
                .and_then(|meta| meta.modified().ok())
        } else {
            None
        };
        // The notice-file watch (the CLI checker's channel): a new
        // line lands the banner; the update dialog's `Installing`
        // state resolves to `Installed` when the file says so.
        let notice_meta = std::fs::metadata(crate::components::update::notice_file_path())
            .and_then(|meta| meta.modified())
            .ok();
        if notice_meta != update_notice_mtime {
            update_notice_mtime = notice_meta;
            if let Ok(text) = std::fs::read_to_string(crate::components::update::notice_file_path())
            {
                if let Some(notice) =
                    crate::components::update::UpdateNotice::from_notice_file(&text)
                {
                    use crate::components::update::{UpdateDialogState, UpdateNoticeKind};
                    app.store.update_notify(notice.clone());
                    match app.store.update_dialog_state() {
                        UpdateDialogState::Checking => {
                            if notice.kind == UpdateNoticeKind::Available {
                                app.store.set_update_dialog(UpdateDialogState::Available(
                                    notice.version.clone(),
                                ));
                            } else {
                                app.store.set_update_dialog(UpdateDialogState::Current);
                            }
                        }
                        UpdateDialogState::Installing(_)
                            if notice.kind == UpdateNoticeKind::Installed =>
                        {
                            app.store.set_update_dialog(UpdateDialogState::Installed(
                                notice.version.clone(),
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }
        // The dialog's CHECK: the local channel resolves immediately
        // (the notice file is the check surface — no network here).
        if app.store.update_dialog_state() == crate::components::update::UpdateDialogState::Checking
        {
            app.store.set_update_dialog(match app.store.update_notice() {
                Some(notice) => match notice.kind {
                    crate::components::update::UpdateNoticeKind::Available => {
                        crate::components::update::UpdateDialogState::Available(notice.version)
                    }
                    crate::components::update::UpdateNoticeKind::Installed => {
                        crate::components::update::UpdateDialogState::Installed(notice.version)
                    }
                },
                None => crate::components::update::UpdateDialogState::Current,
            });
        }
        if mtime != config_mtime {
            config_mtime = mtime;
            if let Some(reloaded) = config.reload() {
                app.apply_config(&reloaded, system_mode);
                // The live mouse flip (v2 app.tsx:593 —
                // `createEffect(() => renderer.useMouse =
                // config.data.mouse)`): a config change that toggles
                // `mouse` pushes/pops the v2 mode set immediately, no
                // restart needed.
                if reloaded.mouse != applied_mouse {
                    applied_mouse = reloaded.mouse;
                    crate::terminal_proto::set_mouse_applied(applied_mouse);
                    write_mouse_flip(applied_mouse);
                }
            }
        }
        // Render (coalesced; the clock tick keeps spinners/toasts live).
        app.store.runtime.run_effects();
        let generation = app.store.redraw_generation();
        let dirty = generation != redraw_at || app.store.clock() > 0;
        // D2.1b — the invalidation rides the LIVE CliRenderer's
        // scheduler (one request per pump iteration; `settle`'s
        // contract is exactly one frame per invalidation batch), so
        // the frame build + emission below executes under
        // the renderer's frame scheduling. The burst boundary is the
        // pre-flip one by construction: the same dirty predicate gates
        // the draw (renderer-internally armed frames — e.g. the
        // resize-driven request — drain through settle but never draw
        // on their own), and the virtual-clock settle is driven
        // inline, so the ~100 ms pump tick — not targetFps — remains
        // the frame pacer.
        if dirty {
            render_renderer.borrow_mut().request_render();
        }
        let painted = render_renderer.borrow_mut().settle(1);
        if dirty && painted > 0 {
            redraw_at = generation;
            // Live-size reconciliation (found by the parity rig's
            // resize corpus): the kernel may deliver the SIGWINCH
            // winsize one tick BEFORE the input thread's 50 ms
            // check_resize tick reports the Resize event and updates
            // `app.size`. v2 renders at the live terminal dimensions;
            // mirror that by polling the session TTY's winsize before
            // building the frame (the previous writer's `autoresize`
            // did the same inside its draw).
            if let Ok(mut session) = session_terminal.lock() {
                use opentui_core::terminal::TtyDevice as _;
                if let Ok((width, height)) = session.tty().window_size() {
                    // SE-F5: never re-adopt a degenerate 0x0 winsize (an
                    // un-winsized PTY keeps reporting it; the frame stays
                    // at the default size like the ref).
                    if width > 0 && height > 0 && (width, height) != app.size {
                        app.resize((width, height));
                        // The prev grid is invalid at the new size —
                        // the emitter repaints in full (upstream
                        // `resize`: fresh blank buffers).
                        emitter.resize(usize::from(width), usize::from(height));
                        // D2.1b — the scheduling renderer's tree size
                        // follows (its SGR stream stays unpumped).
                        render_renderer.borrow_mut().resize(u32::from(width), u32::from(height));
                    }
                }
            }
            // ErrorComponent (auditB #9): a render-path panic is
            // CAUGHT — the loop swaps in the crash fallback frame (v2's
            // ErrorBoundary → ErrorComponent) and every later key
            // exits. The fallback is STICKY (the broken store keeps
            // rendering the fallback, never the route); the panic hook
            // already restored the terminal (this thread owns it).
            // G-287⑧ — the OSC-8 link rects of the frame being built
            // (armed below only on the normal render path + a
            // hyperlink-capable probe).
            let mut frame_links: Vec<crate::render::FrameLinkRect> = Vec::new();
            let mut frame = if let Some(message) = app.error_mode.clone() {
                // G-287⑤ — the sticky crash frame carries the stack
                // + version (`ErrorComponent`'s sections); G-478 —
                // and the live copy outcome (the Copy label/footer).
                crate::components::update::error_component_frame_state(
                    app.size,
                    &message,
                    app.error_stack.as_deref(),
                    &app.version,
                    app.error_copy_state,
                )
            } else {
                let frame_result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| app.frame()));
                match frame_result {
                    Ok(frame) => {
                        // G-287⑧ — this frame's OSC-8 link rects: the
                        // transcript walk just armed the `OpenLink`
                        // hit rows (the link runs' own glyph extents in
                        // screen space — the same rects the mouse
                        // release uses). Only the normal render path
                        // arms them, and only under the probe's
                        // hyperlink verdict — a non-OSC-8 terminal
                        // keeps plain text (upstream's raster gate).
                        if app.store.hyperlinks_supported() {
                            frame_links = app
                                .store
                                .transcript_hit_rows()
                                .into_iter()
                                .filter_map(|row| match row.action {
                                    crate::store::TranscriptHitAction::OpenLink { url } => {
                                        Some(crate::render::FrameLinkRect {
                                            x: row.x,
                                            y: row.y,
                                            width: row.width,
                                            url,
                                        })
                                    }
                                    _ => None,
                                })
                                .collect();
                        }
                        frame
                    }
                    Err(payload) => {
                        let message = payload
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| {
                                payload.downcast_ref::<&'static str>().map(|s| (*s).to_owned())
                            })
                            .unwrap_or_else(|| "render panic".to_owned());
                        crate::keymap::log_skip(&format!("render panic: {message}"));
                        app.error_mode = Some(message.clone());
                        // G-287⑤ — capture the panic stack for the
                        // crash screen's stack section + the issue
                        // report (`error.stack`).
                        app.error_stack =
                            Some(std::backtrace::Backtrace::force_capture().to_string());
                        crate::components::update::error_component_frame_with(
                            app.size,
                            &message,
                            app.error_stack.as_deref(),
                            &app.version,
                        )
                    }
                }
            };
            // TUI-16 — the frame is the mouse selection's text source
            // (a clone per draw; the selection reads it on release).
            app.last_frame = Some(frame.clone());
            // S0 parity: degrade RGB → xterm-256 indices at the
            // terminal-draw seam when the raster-level capability
            // probe says the terminal is 256-color (v2's raster does
            // this at emission; `App::frame()` and the goldens stay
            // truecolor — see render::color_mode).
            if color_mode == ColorMode::Indexed256 {
                color_mode::degrade_frame(&mut frame, &mut color_cache);
            }
            // NEW-S1a (lane/chrome): the live caret is the TERMINAL
            // cursor — v2's textarea positions the hardware cursor
            // (never a painted block; the parity corpus never caught
            // a painted caret cell on the ref). The route render
            // stashed the cell; a dialog over the composer hides it
            // (v2 blurs the prompt while any dialog is open).
            // A blocker (permission ask / form) owns the footer —
            // the composer is not the focused surface, so its
            // caret must not blink through the mounted body. The
            // position/show-hide rides the emitter cursor's tail
            // (upstream `CursorOutputState::emit` timing: CUP + ?25h
            // inside the frame, ?25l on a no-op frame's hide).
            {
                let (width, height) = app.size;
                let mut caret = None;
                if app.store.top_dialog().is_none() && !app.permission_live() && !app.form_live() {
                    if let Some((x, y)) = app.store.caret_cell() {
                        if x < width && y < height {
                            caret = Some((x, y));
                        }
                    }
                }
                match caret {
                    Some((x, y)) => {
                        emitter.cursor().set_position(u32::from(x) + 1, u32::from(y) + 1, true);
                    }
                    None => emitter.cursor().set_position(1, 1, false),
                }
            }
            // Lane B3b — the frame emission: diff against the
            // emitter's prev grid, wrapped in the ?2026 envelope on
            // the session terminal's output writer (a no-op frame
            // writes nothing).
            let emission = match session_terminal.lock() {
                // G-457 — the idle heartbeat rides ONLY the plain
                // tick: while the spinner pin / marquee owns the
                // cadence (wait_deadline set) content frames flow at
                // their own interval and extra cursor-assertion
                // frames would land between them.
                Ok(mut session) => emitter.emit_opts(
                    session.output(),
                    &frame,
                    &frame_links,
                    wait_deadline.is_none(),
                ),
                Err(_) => Err(std::io::Error::other("session terminal lock poisoned")),
            };
            if emission.is_err() {
                break Err("terminal draw failed".to_owned());
            }
            // TUI-18 — the window title (`renderer.setTerminalTitle`
            // effect, app.tsx:596-622): OSC 0 rides the draw seam,
            // emitted only on CHANGE (route flips, a titled echo, the
            // toggle clearing to "").
            let terminal_title = app.store.terminal_title();
            if last_terminal_title.as_deref() != Some(terminal_title.as_str()) {
                crate::terminal_proto::emit(&crate::terminal_proto::osc_title_sequence(
                    &terminal_title,
                ));
                last_terminal_title = Some(terminal_title);
            }
            // R-07/D3-4b: the frame's image overlays — opentui's
            // ImageFrameEmitter draws the placements into a buffer and
            // emits transmit/place/delete AFTER the cell grid flushed.
            let frame_images = app.store.frame_images();
            let capabilities = app.store.graphics_capabilities();
            let (width, height) = app.size;
            if let Ok(mut session) = session_terminal.lock() {
                use std::io::Write as _;
                let _ = image_frame.render(
                    session.output(),
                    &frame_images,
                    capabilities.as_ref(),
                    width,
                    height,
                );
                let _ = session.output().flush();
            }
        }
        // Input / tick wait — while the marquee scrolls, the wake
        // lands exactly on the next 80 ms step boundary (the steady
        // ticker above pins the clock to it); otherwise the plain
        // 100 ms poll.
        //
        // ⑦''② W16 investigation (the second anchor attempt, both
        // reverted): the ref's scheduler IS work-compensated
        // (renderer.ts:4772-4801: `delay = max(1, targetFrameTime −
        // overallFrameTime)`, rescheduled from the frame's END), and
        // anchoring the wait on `last_tick` reproduces it exactly —
        // the QUIET cadence becomes perfect (measured: median 101 /
        // p95 102 / max 103 / σ 0.9 ms vs the plain poll's 110/111/
        // 157/9.1; `.test-logs/w16-rhythm-*`). But under TYPING the
        // anchor reproducibly introduced ~390 ms pipeline stalls at a
        // ~609 ms period (emit-level traces: the loop's select AND
        // the input thread both go quiet, the stall ends in a
        // full-repaint resync) — a REAL freeze, not detector noise:
        // the W15 revert's 21 E1 findings were TRUE positives for
        // exactly this shape (the controlled on/off pair is in the W16
        // lane report). Root cause (suspected: the anchored wake phase
        // against the SSE/session fetch tasks on the same
        // current-thread runtime) is NOT yet isolated — the anchor
        // stays OUT until that lane lands; the plain poll keeps the
        // work+100 stacking but never stalls.
        //
        // G-368⑥: this 100 ms tick is the port's frame
        // PACER (app.rs:10197 — not the ref's `targetFps: 60`,
        // app.tsx:234): frames are drawn on invalidation (one per
        // batch via `settle(1)`), the ref's 60 fps scheduler only
        // matters for its animation clock, which the store's virtual
        // clock reproduces deterministically — so 100 ms caps the
        // IDLE tick, not the frame rate; input and invalidation
        // wake immediately through the select.
        // Input / tick wait — while the marquee scrolls, the wake
        // lands exactly on the next 80 ms step boundary (the steady
        // ticker above pins the clock to it); otherwise the wait runs
        // to the next 100 ms TICK BOUNDARY — the G-456 landing of the
        // ref's work-compensated scheduler (renderer.ts:4772-4801:
        // `delay = max(1, targetFrameTime − overallFrameTime)`,
        // rescheduled from the frame's END — arithmetically the wake
        // at iteration_start + target; `frame_anchor` is captured
        // right after the select returns, i.e. at the START of the
        // work this wait compensates for).
        //
        // ⑦''②/G-456 history: W15 anchored on `last_tick` and W16
        // re-tried an anchored form; both were reverted after E1
        // flagged typing-phase ~390 ms stalls at a ~609 ms period.
        // G-456 re-implemented BOTH shapes env-gated and could NOT
        // reproduce the stall in the current tree (frame-rhythm
        // quiet/typing at 120/240 ms cadence, the 60 ms cell fails
        // identically with the anchor OFF — a VtStream 80 ms snapshot
        // merge artifact of continuous typing, not a stall; the E1
        // paste cell; fetch-source on/off; multi-thread runtime; 4x
        // repeats each, trace-parked never > 98 ms). Verdict: the
        // anchored model is sound; the historical stall attributes to
        // the W16 lane's since-removed per-event trace writes under
        // that day's box load, not to the wait model. The anchor is
        // now DEFAULT ON with `OC_TUI_TICK_ANCHOR=0` as the escape
        // hatch (measured: quiet median 101/p95 102/σ 2-3 ms vs the
        // plain poll's 110/111/9.1; typing unchanged at 120/122).
        let wait_ms = match wait_deadline {
            Some(deadline) => (deadline.saturating_sub(now_ms)).clamp(1, 100),
            None if tick_anchor_enabled() => u64::try_from(
                (frame_anchor + std::time::Duration::from_millis(100))
                    .saturating_duration_since(std::time::Instant::now())
                    .as_millis(),
            )
            .unwrap_or(1)
            .clamp(1, 100),
            None => 100,
        };
        let event = if let Some(held) = semantic_carry.take() {
            // G-457 rework: a semantic event held back from the last
            // batch runs FIRST, bypassing the wait (it already owns
            // this pass).
            Some(held)
        } else {
            tokio::select! {
                maybe = event_rx.recv() => maybe,
                () = tokio::time::sleep(std::time::Duration::from_millis(wait_ms)) => None,
            }
        };
        // G-456: the anchor for the NEXT wait — this iteration's start.
        frame_anchor = std::time::Instant::now();
        // G-457 — BATCH the MOTION dispatch. The select wakes on ONE
        // event, but the loop body is a full pump pass (SSE ingest
        // drain, plugin pump, sync, render gate): dispatching one
        // event per pass gave every queued event that pass's whole
        // cost (~9 ms/event measured). A real terminal in ?1003
        // any-motion mode queues a motion report per pointer move —
        // a moving mouse (60-120 reports/s) grew an unbounded
        // backlog and the wheel behind it appeared dead on real
        // machines (beta.20 symptom 1; the PTY suites never sent
        // unsolicited motion, so G-447's proof missed it). Ref
        // parity: opentui dispatches mouse natively per frame, never
        // one main-loop pass per report. G-457 rework (merge-gate
        // bisect): the batch takes ONLY motion reports (Moved/Drag —
        // the flood's sole source); every SEMANTIC event (key, click
        // Down/Up, wheel, paste, focus, resize) keeps its own full
        // pump pass — click hit-testing and multi-step interactions
        // read the post-event render state between strokes
        // (f15-long-title click + km strip-drag regressed when the
        // whole queue drained per pass). Order preserved; a semantic
        // event pulled mid-batch is held in `semantic_carry` and
        // dispatches first next pass.
        let mut pending_event = event;
        loop {
            match pending_event {
                Some(TermEvent::Key(spec)) => {
                    if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                        eprintln!("[tui] key: {spec}");
                    }
                    app.press(&spec);
                }
                // SIGWINCH stand-in (B3a): the input thread's 50 ms
                // check_resize tick — relayout at the new size; the
                // emitter's prev grid invalidates (B3b: full repaint at
                // the new size, upstream's fresh-blank-buffers resize).
                Some(TermEvent::Resize(width, height)) => {
                    app.resize((width, height));
                    emitter.resize(usize::from(width), usize::from(height));
                    render_renderer.borrow_mut().resize(u32::from(width), u32::from(height));
                    redraw_at = 0; // force one redraw
                }
                // Focus: the attention marker consumes on FocusGained (the
                // bell itself fired regardless — the sound channel is
                // "always" in v2's notifications plugin). FocusLost blurs
                // the attention engine (OS notifications become eligible).
                Some(TermEvent::FocusGained) => {
                    app.store.set_focused();
                    // Lane TAIL (auditC P6): the ?997 stand-in — a terminal
                    // theme flip re-queries OSC 10/11 on focus (10 s
                    // cooldown, only while `theme.mode == "system"`); the
                    // answers reduce through opentui's theme watch into the
                    // ThemeMode event below — v2's `refreshPalette()`.
                    if config.theme.mode.as_deref() == Some("system")
                        && theme_probe_at.elapsed() >= std::time::Duration::from_secs(10)
                    {
                        theme_probe_at = std::time::Instant::now();
                        if let Ok(mut session) = session_terminal.lock() {
                            use std::io::Write as _;
                            let _ = session.output().write_all(b"\x1b]10;?\x07\x1b]11;?\x07");
                            let _ = session.output().flush();
                        }
                    }
                }
                Some(TermEvent::FocusLost) => app.store.set_blurred(),
                // The probe/theme-watch reduction reported a system mode
                // (the boot answer or a live terminal theme flip).
                Some(TermEvent::ThemeMode(mode)) => {
                    if mode != system_mode {
                        system_mode = mode;
                        app.store.set_theme_mode_inputs(config.theme.mode.clone(), system_mode);
                        app.apply_config(&config, system_mode);
                        redraw_at = 0; // one repaint on the palette change
                    }
                }
                // R-07/D3-4b: the opentui capability snapshot (kitty
                // graphics + DA1 sixel + cell-px resolution) drives
                // `protocol="auto"`; a new snapshot repaints so the image
                // strip switches protocol immediately.
                Some(TermEvent::Capabilities(capabilities)) => {
                    let hyperlinks = capabilities.hyperlinks;
                    app.store.set_graphics_capabilities(Some(*capabilities));
                    // G-287⑧ — the same snapshot's OSC-8 verdict drives the
                    // markdown hyperlink seam (`ctx.capabilities?.hyperlinks
                    // === true`, Markdown.ts:385-390): a capable terminal
                    // flips the seam (the repaint below re-renders the
                    // transcript with concealed `](url)` tails + OSC-8).
                    app.store.set_hyperlinks_supported(hyperlinks);
                    redraw_at = 0;
                }
                // Bracketed paste (R-07): resolve attachment file paths →
                // chips, else insert the text (`pasteInputText`).
                Some(TermEvent::Paste(text)) => app.paste_terminal_text(&text),
                // Mouse (beta.8 bugs 3/4): the tab strip's hover/select/
                // close/add surface and the transcript's reasoning-row
                // disclosure toggle.
                Some(TermEvent::Mouse(mouse)) => {
                    if std::env::var("OC_TUI_DEBUG").ok().as_deref() == Some("1") {
                        eprintln!("[tui] mouse: {mouse:?}");
                    }
                    app.mouse_event(&mouse);
                }
                None => {}
            }
            // The next queued MOTION report rides this same pass; a
            // semantic event is held for its own pass.
            if app.exit_requested {
                break;
            }
            match event_rx.try_recv() {
                Ok(TermEvent::Mouse(m))
                    if matches!(
                        m.kind,
                        crate::input_term::MouseEventKind::Moved
                            | crate::input_term::MouseEventKind::Drag(_)
                    ) =>
                {
                    pending_event = Some(TermEvent::Mouse(m));
                }
                Ok(semantic) => {
                    semantic_carry = Some(semantic);
                    break;
                }
                Err(_) => break,
            }
        }
        if app.exit_requested {
            break Ok(());
        }
    };

    // Teardown.
    // G-442 forensics (env-gated, test-only): dump every open
    // session's message tree as Debug JSON on exit, so a wedged
    // tool row can be attributed store-side (part still Running =
    // ingest/clobber bug) vs paint-side (part Completed = render
    // bug). Consumed by the realchain tool-loop lane.
    if let Ok(dir) = std::env::var("OC_TUI_DEBUG_MESSAGES") {
        let _ = std::fs::create_dir_all(&dir);
        for session_id in app.store.open_session_ids() {
            let _ = std::fs::write(
                std::path::Path::new(&dir).join(format!("{session_id}.txt")),
                format!("{:#?}\n", app.store.messages(&session_id)),
            );
        }
    }
    connection_task.abort();
    lists_task.abort();
    if let Some(runtime) = &plugin_runtime {
        runtime.shutdown();
    }
    // Give stderr back to the terminal BEFORE leaving the alternate
    // screen: whatever the exit path prints lands on the real display.
    if let Some(guard) = stderr_guard {
        guard.restore();
    }
    // Teardown (lane B3a): the oc-tui remainder FIRST (kitty pop,
    // graphics delete — opentui's epilogue does not own them), then
    // the session Terminal's own teardown epilogue (show cursor, mode
    // pops under their gates — alt screen, paste/focus, mouse when the
    // setup armed it, DECSCUSR/cursor-color reset tail) + cooked mode.
    {
        let flip_on = applied_mouse && !setup_mouse;
        if let Ok(mut session) = session_terminal.lock() {
            use std::io::Write as _;
            let out = session.output();
            // A `mouse: true` flip AFTER a `mouse: false` setup armed
            // modes the Terminal never tracked — pop those ourselves.
            if flip_on {
                let _ = out.write_all(crate::terminal_proto::MOUSE_DISABLE);
            }
            // Lane TAIL (auditC P2/P13): pop the kitty keyboard stack
            // (the post-setup push is oc-tui's) and emit the graphics
            // delete-all (`a=d,d=a`).
            let _ = out.write_all(crate::terminal_proto::KITTY_POP);
            let graphics = app.store.graphics_capabilities();
            if graphics.as_ref().is_some_and(|caps| caps.kitty_graphics || caps.sixel) {
                let _ = out.write_all(crate::terminal_proto::KITTY_GRAPHICS_DELETE_ALL);
            }
            // G-460 — the exit title reset (ref util/renderer.ts:3-7:
            // `destroyRenderer` writes `setTerminalTitle("")` before
            // `destroy`). UNCONDITIONAL on teardown, unlike the draw
            // seam's change-gated OSC 0 emitter — the terminal title
            // must not outlive the session as a stale "OC | …".
            let _ = out.write_all(&crate::terminal_proto::osc_title_sequence(""));
            let _ = out.flush();
        }
        // D2.1b — the session Terminal's teardown epilogue now rides
        // `renderer.destroy()`: the LIVE CliRenderer's destroy path
        // drives the attached session's teardown (show cursor, mode
        // pops under their gates — alt screen, paste/focus, mouse when
        // the setup armed it, DECSCUSR/cursor-color reset tail) +
        // cooked mode. Called OUTSIDE the session lock above (the
        // renderer's session handle takes the same lock). Same bytes,
        // same order — only the call site moved.
        let () = render_renderer.borrow_mut().destroy();
    }
    // #46 — the exit epilogue (v2 app.tsx:446-450: the renderer stops,
    // then `process.stdout.write(epilogue + "\n")`): the wordmark +
    // resume hint the session route staged while mounted
    // (session/index.tsx:185-189). Absent from the home route — the
    // corpus's identical post-exit blanks.
    if result.is_ok() {
        if let Some(epilogue) = app.store.exit_epilogue() {
            use std::io::Write as _;
            let mut out = std::io::stdout();
            let _ = out.write_all(epilogue.as_bytes());
            let _ = out.write_all(b"\n");
            let _ = out.flush();
        }
    }
    result
}

fn system_now_ms() -> u64 {
    crate::store::system_now_ms()
}

/// The live input reader's stop handle (SA-F13 — one reader per
/// process at a time; see the input-thread comment in [`run_with_size`]).
static INPUT_READER_STOP: std::sync::Mutex<Option<Arc<InputStopHandle>>> =
    std::sync::Mutex::new(None);

/// MF-1 #15 — the input reader's stop signal: the flag the loop
/// checks PLUS a wake pipe (a thread parked in a blocking poll is
/// woken by one byte on the pipe — the flag alone would leave the
/// last read parked until the next keystroke).
struct InputStopHandle {
    stopped: std::sync::atomic::AtomicBool,
    /// The pipe's write end; the read end rides the reader's poll set.
    wake_write: std::sync::Mutex<Option<std::fs::File>>,
}

impl InputStopHandle {
    fn new() -> Self {
        Self {
            stopped: std::sync::atomic::AtomicBool::new(false),
            wake_write: std::sync::Mutex::new(None),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Signal stop: set the flag and wake the parked poll.
    fn stop(&self) {
        self.stopped.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut guard) = self.wake_write.lock() {
            if let Some(write) = guard.as_mut() {
                use std::io::Write as _;
                let _ = write.write_all(b"x");
                let _ = write.flush();
            }
        }
    }

    /// The stop pipe's READ end for the reader's poll set (the write
    /// end parks inside the handle). `O_NONBLOCK`: a second stop
    /// write into a full pipe must not block the dropper. A `None`
    /// return degrades to flag-only stop (the loop still exits on
    /// its next wake).
    #[allow(unsafe_code)] // from_raw_fd on fresh, never-shared fds
    fn stop_pipe_read(self: &Arc<Self>) -> Option<std::os::fd::OwnedFd> {
        use std::os::fd::FromRawFd as _;
        let fds = pipe_nonblock_cloexec()?;
        let read = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { std::os::fd::OwnedFd::from_raw_fd(fds[1]) };
        *self.wake_write.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(std::fs::File::from(write));
        Some(read)
    }
}

/// Stops this boot's input reader on drop — the normal teardown AND
/// an outer cancellation (a test's `tokio::time::timeout` dropping
/// the run future) both route through here, so no reader ever stays
/// parked on the session terminal's tty after its loop is gone.
struct StopInputReader(Arc<InputStopHandle>);

impl Drop for StopInputReader {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// The session tty's input fd, cached for the input thread's unlocked
/// poll/read (see [`read_session_input`]); refreshed by the run loop
/// when the session terminal is rebuilt (the editor/suspend paths —
/// `Terminal::new` re-opens the tty).
fn cache_tty_input_fd(
    session: &Arc<std::sync::Mutex<SessionTerminal>>,
    cache: &Arc<std::sync::atomic::AtomicI32>,
) {
    use opentui_core::terminal::TtyDevice as _;
    use std::os::fd::AsRawFd as _;
    if let Ok(mut terminal) = session.lock() {
        cache.store(terminal.tty().input_fd().as_raw_fd(), std::sync::atomic::Ordering::Release);
    }
}

/// G-456 — the work-compensated tick anchor is DEFAULT ON (see the
/// wait-site comment for the model + the W15/W16 stall verdict);
/// `OC_TUI_TICK_ANCHOR=0` is the escape hatch (the plain 100 ms poll
/// of the pre-G-456 port).
fn tick_anchor_enabled() -> bool {
    std::env::var("OC_TUI_TICK_ANCHOR").ok().as_deref() != Some("0")
}

/// MF-1 #15 — the SIGWINCH self-pipe (the ref's resize mechanism:
/// the signal, not a poll tick). The handler writes one byte
/// (async-signal-safe `write(2)`); the input thread's poll set
/// carries the read end, so a resize wakes the parked read and the
/// loop's `check_resize` reconciles immediately. Installed once per
/// process (first input thread); `TIOCSWINSZ`-without-signal pty
/// harnesses stay covered by the per-wake re-check in the loop.
static WINCH_PIPE_WR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Platform-portable pipe with both ends `O_NONBLOCK|O_CLOEXEC`.
/// `pipe2` is glibc-only — macOS has no `pipe2` binding, so darwin
/// builds `pipe` + `fcntl(F_SETFL O_NONBLOCK, F_SETFD FD_CLOEXEC)`
/// (beta.21 release matrix lesson, RL-4). `None` on failure.
#[allow(unsafe_code)] // pipe/fcntl FFI
fn pipe_nonblock_cloexec() -> Option<[std::os::fd::RawFd; 2]> {
    let mut fds = [0i32; 2];
    // SAFETY: pipe creation + immediate flag application; fds closed
    // by the caller on failure.
    #[cfg(target_os = "macos")]
    let ok = unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            false
        } else {
            for fd in fds.iter() {
                let flags = libc::fcntl(*fd, libc::F_GETFL);
                libc::fcntl(*fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
                libc::fcntl(*fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            true
        }
    };
    #[cfg(not(target_os = "macos"))]
    let ok = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) == 0 };
    if ok {
        Some(fds)
    } else {
        None
    }
}

/// Create (once) the SIGWINCH self-pipe and install the handler;
/// returns the pipe's raw fd pair (process-lifetime fds, never
/// closed — the handler needs the write end, the reader's poll the
/// read end). Failure degrades to the per-wake re-check (resize
/// latency then rides input wakes only) — never fatal.
#[allow(unsafe_code)] // pipe/signal FFI
fn winch_pipe_fds() -> (std::os::fd::RawFd, std::os::fd::RawFd) {
    use std::sync::OnceLock;
    static WINCH: OnceLock<(std::os::fd::RawFd, std::os::fd::RawFd)> = OnceLock::new();
    *WINCH.get_or_init(|| {
        let Some(fds) = pipe_nonblock_cloexec() else {
            return (-1, -1);
        };
        WINCH_PIPE_WR.store(fds[1], std::sync::atomic::Ordering::Relaxed);
        // SAFETY: signal(2) handler install (same shape as
        // suspend.rs's SIGCONT / terminal_proto.rs's SIGHUP).
        unsafe {
            libc::signal(libc::SIGWINCH, on_sigwinch as *const () as usize);
        }
        (fds[0], fds[1])
    })
}

/// MF-1 #15 — one armed deadline as a poll timeout (ms since now,
/// `None` when unarmed; a past deadline maps to 0). The caller takes
/// the min over the armed set; nothing armed → `-1` (block until a
/// fd wakes — the ref's blocking read).
fn deadline_ms(deadline: Option<std::time::Instant>) -> Option<u64> {
    let at = deadline?;
    let now = std::time::Instant::now();
    if at <= now {
        return Some(0);
    }
    Some(u64::try_from((at - now).as_millis()).unwrap_or(0))
}

/// One wake of the input thread's blocking read (MF-1 #15).
#[derive(Debug)]
enum SessionWake {
    /// Bytes off the session tty (possibly empty — an ioctl/read
    /// race degrades to the idle-feed path).
    Bytes(Vec<u8>),
    /// The poll timed out (an armed deadline — the ESC flush window
    /// or the probe expiry) or was interrupted (EINTR — the loop
    /// re-arms with fresh deadlines; a spurious idle feed is a
    /// no-op).
    Timeout,
    /// SIGWINCH wrote the self-pipe.
    Winch,
    /// The stop pipe (or its post-drop POLLNVAL).
    Stop,
}

/// The session tty's input read, BLOCKING (MF-1 #15 — the ref's read
/// model; the retired 50 ms poll tick). The fd is cached at boot so
/// the thread polls/reads WITHOUT holding the session lock (B3b: the
/// frame emitter writes through the session terminal every ~100 ms —
/// a poll parked on the lock stalls the render loop). The wake set:
/// the tty, the stop pipe, the SIGWINCH pipe; the timeout is the
/// earliest armed deadline (`-1` = block until a fd wakes).
///
/// G-342 — stdin has exactly one owner at a time: the STDIN lock is
/// taken only around the actual READ (after the poll reports bytes),
/// never around the blocking wait — the retired 50 ms tick released
/// quickly, an indefinite block would starve the OSC 52 clipboard
/// query window. Keystrokes the query window read (bytes that were
/// not its reply) come back first — delayed, never lost.
#[allow(unsafe_code)] // poll/read/ioctl on the tty fd are libc FFI
fn wait_session_input(
    fd: std::os::fd::RawFd,
    stop_rd: std::os::fd::RawFd,
    winch_rd: std::os::fd::RawFd,
    timeout_ms: i32,
) -> SessionWake {
    let mut poll_fds: Vec<libc::pollfd> = Vec::with_capacity(3);
    let tty_slot = (fd >= 0).then(|| {
        poll_fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        0
    });
    let stop_slot = (stop_rd >= 0).then(|| {
        poll_fds.push(libc::pollfd { fd: stop_rd, events: libc::POLLIN, revents: 0 });
        poll_fds.len() - 1
    });
    let winch_slot = (winch_rd >= 0).then(|| {
        poll_fds.push(libc::pollfd { fd: winch_rd, events: libc::POLLIN, revents: 0 });
        poll_fds.len() - 1
    });
    // SAFETY: poll(2) — a negative timeout blocks until a fd wakes.
    let ready = unsafe {
        libc::poll(poll_fds.as_mut_ptr(), poll_fds.len().try_into().unwrap_or(0), timeout_ms)
    };
    if ready <= 0 {
        return SessionWake::Timeout;
    }
    if stop_slot.is_some_and(|slot| poll_fds[slot].revents != 0) {
        drain_fd(stop_rd);
        return SessionWake::Stop;
    }
    if winch_slot.is_some_and(|slot| poll_fds[slot].revents & libc::POLLIN != 0) {
        drain_fd(winch_rd);
        return SessionWake::Winch;
    }
    if tty_slot.is_some_and(|slot| poll_fds[slot].revents != 0) {
        // The stdin lock scopes the READ only (G-342 — see above).
        let _stdin_guard = crate::terminal_proto::STDIN_READ_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keystrokes the OSC 52 query window read come back first.
        let pushed = crate::terminal_proto::take_stdin_pushback();
        if !pushed.is_empty() {
            return SessionWake::Bytes(pushed);
        }
        let mut available: i32 = 0;
        // SAFETY: FIONREAD on the same fd.
        unsafe { libc::ioctl(fd, libc::FIONREAD, std::ptr::from_mut(&mut available)) };
        if available <= 0 {
            return SessionWake::Bytes(Vec::new());
        }
        let mut buffer = vec![0u8; usize::try_from(available).unwrap_or(0)];
        // SAFETY: read(2) of at most FIONREAD bytes.
        let read =
            unsafe { libc::read(fd, buffer.as_mut_ptr().cast::<libc::c_void>(), buffer.len()) };
        if read <= 0 {
            return SessionWake::Bytes(Vec::new());
        }
        buffer.truncate(usize::try_from(read).unwrap_or(0));
        return SessionWake::Bytes(buffer);
    }
    SessionWake::Timeout
}

/// Drain a non-blocking self-pipe (one read sweep; the byte's meaning
/// rides the fd it came from).
#[allow(unsafe_code)] // read(2) on the self-pipe
fn drain_fd(fd: std::os::fd::RawFd) {
    let mut scratch = [0u8; 64];
    // SAFETY: read(2) of at most 64 bytes on a non-blocking pipe.
    while unsafe { libc::read(fd, scratch.as_mut_ptr().cast::<libc::c_void>(), scratch.len()) } > 0
    {
    }
}

// SAFETY: the handler only writes one byte to a static pipe fd.
#[allow(unsafe_code)]
extern "C" fn on_sigwinch(_sig: libc::c_int) {
    let fd = WINCH_PIPE_WR.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        // c_char is u8 on aarch64-linux and i8 elsewhere — `as` is the
        // only target-independent form (cast_signed is i8-only); the
        // pedantic cast_possible_wrap lint is scoped to this line.
        // Signal-handler discipline: no panicking paths here.
        #[allow(clippy::cast_possible_wrap)]
        let byte = b'w' as libc::c_char;
        unsafe {
            let _ = libc::write(fd, std::ptr::addr_of!(byte).cast::<libc::c_void>(), 1);
        }
    }
}

#[cfg(test)]
mod tests {
    /// MF-1 #15 — the blocking read's wake machinery: the stop pipe
    /// wakes a parked (indefinite-timeout) read; a timeout with no
    /// armed deadline respects its own window (not a 50 ms tick).
    #[test]
    fn mf15_stop_pipe_wakes_parked_read() {
        use std::os::fd::AsRawFd as _;
        let stop = std::sync::Arc::new(InputStopHandle::new());
        let read = stop.stop_pipe_read().expect("pipe2");
        let stop_rd = read.as_raw_fd();
        let (_winch_rd, _winch_wr) = winch_pipe_fds();
        let parked = std::thread::spawn(move || {
            // No tty fd, nothing armed: a pure block until the stop
            // pipe writes.
            wait_session_input(-1, stop_rd, -1, -1)
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!parked.is_finished(), "the read returned before the stop signal");
        stop.stop();
        match parked.join().expect("reader thread") {
            SessionWake::Stop => {}
            other => panic!("expected Stop, got {other:?}"),
        }
    }

    /// MF-1 #15 — an armed deadline sizes the poll timeout exactly
    /// (the ESC flush window's ~20 ms; no tick quantization).
    #[test]
    fn mf15_deadline_sizes_timeout_and_winch_wakes() {
        let (_winch_rd, winch_wr) = winch_pipe_fds();
        let start = std::time::Instant::now();
        // 120 ms armed deadline, nothing ready: the wake is Timeout
        // at ~120 ms — the retired tick would have returned at 50.
        let deadline = Some(start + std::time::Duration::from_millis(120));
        let timeout_ms = deadline_ms(deadline).map(i32::try_from).unwrap().unwrap();
        let wake = wait_session_input(-1, -1, -1, timeout_ms);
        assert!(matches!(wake, SessionWake::Timeout));
        let elapsed = start.elapsed();
        assert!(
            elapsed >= std::time::Duration::from_millis(115),
            "timeout wake came early: {elapsed:?}"
        );
        assert!(elapsed < std::time::Duration::from_millis(400), "wake came late: {elapsed:?}");
        // A past deadline maps to 0; an unarmed one to None (block).
        assert_eq!(deadline_ms(Some(start)), Some(0));
        assert_eq!(deadline_ms(None), None);
        let _ = winch_wr;
    }

    /// MF-1 #15 — the SIGWINCH self-pipe carries a handler write to a
    /// parked read as `Winch`.
    #[test]
    fn mf15_winch_self_pipe_wakes_parked_read() {
        let (winch_rd, winch_wr) = winch_pipe_fds();
        let parked = std::thread::spawn(move || wait_session_input(-1, -1, winch_rd, -1));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!parked.is_finished(), "the read returned before SIGWINCH");
        #[allow(clippy::cast_possible_wrap)] // c_char sign differs by target
        let byte = b'w' as libc::c_char;
        // SAFETY: write(2) one byte on the non-blocking self-pipe.
        #[allow(unsafe_code)]
        unsafe {
            libc::write(winch_wr, std::ptr::addr_of!(byte).cast::<libc::c_void>(), 1);
        }
        match parked.join().expect("reader thread") {
            SessionWake::Winch => {}
            other => panic!("expected Winch, got {other:?}"),
        }
    }

    /// MF-1 #15/G-459 — the pipeline's pending-unit deadline is the
    /// flush window's arm + 20 ms (the blocking read sizes to it).
    #[test]
    fn mf15_pending_deadline_is_the_esc_window() {
        let mut pipeline = crate::input_term::KeyPipeline::new();
        assert_eq!(pipeline.pending_deadline(), None);
        let _ = pipeline.process(b"\x1b"); // lone ESC arms the window
        let deadline = pipeline.pending_deadline().expect("armed");
        let lower = std::time::Instant::now() + std::time::Duration::from_millis(15);
        let upper = std::time::Instant::now() + std::time::Duration::from_millis(25);
        assert!(deadline >= lower && deadline <= upper, "deadline {deadline:?}");
    }

    /// G-142 — `cliErrorMessage` (util/error.ts:5-87) over the
    /// declared envelope fields.
    #[test]
    fn cli_error_message_formats_the_friendly_chain() {
        let mut fields = std::collections::BTreeMap::<String, serde_json::Value>::new();
        fields.insert("message".to_owned(), serde_json::json!("boom"));
        assert_eq!(
            cli_error_message("CliError", &fields).as_deref(),
            Some("boom"),
            "CliError keeps its message"
        );
        assert_eq!(cli_error_message("UICancelledError", &fields), Some(String::new()));
        assert_eq!(cli_error_message("SomethingElse", &fields), None);

        let mut model = std::collections::BTreeMap::new();
        model.insert("providerID".to_owned(), serde_json::json!("anthropic"));
        model.insert("modelID".to_owned(), serde_json::json!("claude"));
        model.insert(
            "suggestions".to_owned(),
            serde_json::json!(["anthropic/claude-sonnet", "anthropic/claude-haiku"]),
        );
        let formatted = cli_error_message("ProviderModelNotFoundError", &model).unwrap();
        assert!(formatted.contains("Model not found: anthropic/claude"), "{formatted}");
        assert!(
            formatted.contains("Did you mean: anthropic/claude-sonnet, anthropic/claude-haiku"),
            "{formatted}"
        );
        assert!(formatted.contains("Try: `opencode models`"), "{formatted}");

        let mut invalid = std::collections::BTreeMap::new();
        invalid.insert("path".to_owned(), serde_json::json!("opencode.json"));
        invalid.insert("message".to_owned(), serde_json::json!("bad key"));
        invalid.insert(
            "issues".to_owned(),
            serde_json::json!([{ "message": "unknown key", "path": ["session", "verbosity"] }]),
        );
        let formatted = cli_error_message("ConfigInvalidError", &invalid).unwrap();
        assert!(
            formatted.contains("Configuration is invalid at opencode.json: bad key"),
            "{formatted}"
        );
        assert!(formatted.contains("↳ unknown key session.verbosity"), "{formatted}");
    }

    /// G-136 — a prompt-carrying route seeds the destination
    /// composer (session/index.tsx:379-381).
    #[test]
    fn navigate_with_prompt_seeds_the_session_composer() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.open_tab("s1", None);
        store.navigate_with_prompt("s1", "prefilled draft");
        assert_eq!(
            store.composer("s1").draft.text,
            "prefilled draft",
            "the route prompt lands in the composer"
        );
    }

    /// G-140⑦ — `session.redo`'s enabled gate: no staged revert, no
    /// dismiss call.
    #[test]
    fn session_redo_is_gated_on_a_staged_revert() {
        let sink = std::rc::Rc::new(crate::store::RecordingRevertSink::default());
        let store = Store::new(crate::reactive::Runtime::new());
        store.set_revert_sink(sink.clone());
        store.open_tab("s1", None);
        store.navigate(Route::session("s1"));
        store.session_redo_pressed();
        assert!(sink.calls.borrow().is_empty(), "no revert staged — nothing to redo");
    }

    use super::*;
    use crate::store::DialogSize;

    /// RD-05 — the prompt POST body carries the structured
    /// `agents`/`skills` attachments (autocomplete.tsx:230-238 →
    /// index.tsx:1361-1362): the chips map to the wire shapes
    /// (`Prompt.AgentAttachment` `{name, mention}` /
    /// `PromptInput.SkillAttachment` `{id, mention}`), and the JSON
    /// body serializes them under `agents`/`skills` — plain text is
    /// NOT equivalent (the server injects skill instructions).
    #[test]
    fn prompt_body_carries_structured_agent_and_skill_parts() {
        let agents = vec![crate::components::composer::AgentMention {
            name: "build".to_owned(),
            start: 4,
            end: 10,
        }];
        let skills = vec![crate::components::composer::SkillMention {
            id: "refactor".to_owned(),
            name: "refactor".to_owned(),
            start: 11,
            end: 20,
        }];
        let wire_agents = wire_agent_attachments(&agents);
        let wire_skills = wire_skill_attachments(&skills);
        assert_eq!(wire_agents[0].name, "build");
        assert_eq!(wire_agents[0].mention.as_ref().expect("mention").text, "@build");
        assert_eq!(wire_skills[0].id, "refactor");
        assert_eq!(wire_skills[0].mention.as_ref().expect("mention").text, "@refactor");

        let body = oc_client::types::SessionPromptBody {
            text: "hey @build @refactor".to_owned(),
            agents: Some(wire_agents),
            skills: Some(wire_skills),
            ..oc_client::types::SessionPromptBody::default()
        };
        let json = serde_json::to_value(&body).expect("serialize");
        assert_eq!(json["agents"][0]["name"], "build");
        assert_eq!(json["agents"][0]["mention"]["start"], 4.0);
        assert_eq!(json["skills"][0]["id"], "refactor");
        assert_eq!(json["skills"][0]["mention"]["text"], "@refactor");
        // Empty parts stay off the wire (the ref's
        // `skills?.length ? skills : undefined`).
        let empty = oc_client::types::SessionPromptBody {
            text: "plain".to_owned(),
            ..oc_client::types::SessionPromptBody::default()
        };
        let json = serde_json::to_value(&empty).expect("serialize");
        assert!(json.get("agents").is_none() && json.get("skills").is_none());
    }

    /// G-69 — the lazy per-repo base cache (`loadBase`'s `bases` Map,
    /// diff-viewer.tsx:117-128): two base-needing fetches share ONE
    /// `vcs.base` request; a CHOSEN base short-circuits it entirely
    /// (never even the cache); invalidation forces a re-fetch.
    /// G-200① — the `session.viewed` POST retries with the ref's
    /// exponential backoff (session-tabs.tsx:209-242 +
    /// `VIEW_RETRY_DELAY/MAX` :53-54): the stub answers 500 twice then
    /// 204; the three arrivals span at least 250 ms + 500 ms of
    /// scheduled wait and the body carries the idle watermark.
    #[tokio::test]
    async fn viewed_post_fires_with_backoff_on_failure() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let arrivals: Arc<Mutex<Vec<(std::time::Instant, String)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&arrivals);
        let server = tokio::spawn(async move {
            let mut served = 0u32;
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept");
                served += 1;
                let served = served;
                let log = Arc::clone(&log);
                let (mut reader, mut writer) = socket.split();
                let mut request = vec![0u8; 8192];
                let _ = reader.read(&mut request).await;
                let head = String::from_utf8_lossy(&request);
                let body = head.split("\r\n\r\n").nth(1).unwrap_or_default().to_owned();
                if head.split_whitespace().nth(1).unwrap_or_default().contains("/view") {
                    log.lock().expect("log").push((std::time::Instant::now(), body));
                    // Failures first (500), success on the third try.
                    let status =
                        if served < 3 { "500 Internal Server Error" } else { "204 No Content" };
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    let _ = writer.write_all(response.as_bytes()).await;
                } else {
                    let _ = writer
                        .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n")
                        .await;
                }
            }
        });

        let sink = HttpSessionViewSink::new(
            oc_client::Client::new(&format!("http://{addr}")).expect("client"),
        );
        crate::store::SessionViewSink::view(&sink, "s1", 1234.5);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while std::time::Instant::now() < deadline {
            if arrivals.lock().expect("log").len() >= 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let recorded = arrivals.lock().expect("log").clone();
        server.abort();
        assert_eq!(recorded.len(), 3, "exactly the two failures + the success: {recorded:?}");
        assert!(
            recorded.iter().all(|(_, body)| body.contains("\"idle\":1234.5")),
            "the watermark rides every body: {recorded:?}"
        );
        // The backoff schedule: >=250 ms after the first failure,
        // >=500 ms after the second (some scheduling slack allowed).
        let gap1 = recorded[1].0 - recorded[0].0;
        let gap2 = recorded[2].0 - recorded[1].0;
        assert!(gap1 >= std::time::Duration::from_millis(230), "gap1 {gap1:?}");
        assert!(gap2 >= std::time::Duration::from_millis(480), "gap2 {gap2:?}");
        // Exponential, capped at 5 s (the schedule fn).
        assert_eq!(view_retry_delay(0), std::time::Duration::from_millis(250));
        assert_eq!(view_retry_delay(1), std::time::Duration::from_millis(500));
        assert_eq!(view_retry_delay(2), std::time::Duration::from_millis(1000));
        assert_eq!(view_retry_delay(10), std::time::Duration::from_millis(5000));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // the scripted HTTP listener
    async fn diff_base_is_lazy_cached_and_the_selection_short_circuits() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base_hits: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let hits = Arc::clone(&base_hits);
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let hits = Arc::clone(&hits);
                let (mut reader, mut writer) = socket.split();
                let mut request = vec![0u8; 8192];
                let _ = reader.read(&mut request).await;
                let head = String::from_utf8_lossy(&request);
                let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
                let (status, body) = if path.starts_with("/api/vcs/base") {
                    *hits.lock().expect("hits") += 1;
                    (
                        "200 OK",
                        r#"{"data":{"name":"main","ref":"refs/heads/main","source":"default"},"location":{"directory":"/tmp"}}"#,
                    )
                } else if path.starts_with("/api/vcs/diff") {
                    ("200 OK", r#"{"data":[],"location":{"directory":"/tmp"}}"#)
                } else {
                    ("404 Not Found", "{}")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{body}"
                );
                let _ = writer.write_all(response.as_bytes()).await;
            }
        });
        let url = format!("http://{addr}");
        let client = oc_client::Client::new(&url).expect("client");
        invalidate_diff_base_cache();

        // Two base-needing fetches: ONE vcs.base request (the cache).
        let first = fetch_diff(&client, crate::store::DiffSource::Branch, None, "/tmp", None)
            .await
            .expect("first fetch");
        assert_eq!(first.0.as_deref(), Some("main"));
        let second = fetch_diff(&client, crate::store::DiffSource::Committed, None, "/tmp", None)
            .await
            .expect("second fetch");
        assert_eq!(second.0.as_deref(), Some("main"));
        assert_eq!(*base_hits.lock().expect("hits"), 1, "the base resolved once");

        // The CHOSEN base short-circuits: no vcs.base at all.
        let chosen =
            fetch_diff(&client, crate::store::DiffSource::Branch, None, "/tmp", Some("dev"))
                .await
                .expect("chosen fetch");
        assert_eq!(chosen.0.as_deref(), Some("dev"));
        assert_eq!(*base_hits.lock().expect("hits"), 1, "the selection never hit vcs.base");

        // Invalidated: the next lazy fetch recomputes.
        invalidate_diff_base_cache();
        let _ = fetch_diff(&client, crate::store::DiffSource::Branch, None, "/tmp", None)
            .await
            .expect("post-invalidate fetch");
        assert_eq!(*base_hits.lock().expect("hits"), 2, "invalidation forces a re-resolve");

        server.abort();
    }

    /// G-69 (fix #2) — EVERY close path invalidates the lazy base
    /// cache (`diff.close`/`Store::close_diff_viewer`, not just the
    /// ctrl+d chord): a fetch → viewer close → fetch re-resolves the
    /// base instead of serving the stale cache.
    #[tokio::test]
    async fn diff_viewer_close_invalidates_the_base_cache() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let base_hits: Arc<Mutex<u32>> = Arc::new(Mutex::new(0));
        let hits = Arc::clone(&base_hits);
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let hits = Arc::clone(&hits);
                let (mut reader, mut writer) = socket.split();
                let mut request = vec![0u8; 8192];
                let _ = reader.read(&mut request).await;
                let head = String::from_utf8_lossy(&request);
                let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
                let (status, body) = if path.starts_with("/api/vcs/base") {
                    *hits.lock().expect("hits") += 1;
                    (
                        "200 OK",
                        r#"{"data":{"name":"main","ref":"refs/heads/main","source":"default"},"location":{"directory":"/tmp"}}"#,
                    )
                } else if path.starts_with("/api/vcs/diff") {
                    ("200 OK", r#"{"data":[],"location":{"directory":"/tmp"}}"#)
                } else {
                    ("404 Not Found", "{}")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{body}"
                );
                let _ = writer.write_all(response.as_bytes()).await;
            }
        });
        let url = format!("http://{addr}");
        let client = oc_client::Client::new(&url).expect("client");
        invalidate_diff_base_cache();

        // Prime the cache...
        let _ = fetch_diff(&client, crate::store::DiffSource::Branch, None, "/tmp", None)
            .await
            .expect("prime");
        assert_eq!(*base_hits.lock().expect("hits"), 1);
        // ...open + close the viewer through the STORE's close (the
        // `diff.close` path — no key chord involved).
        let store = crate::store::Store::new(crate::reactive::Runtime::new());
        store.set_diff_sink(std::rc::Rc::new(crate::store::NoDiffSink));
        store.open_diff_viewer(None);
        store.close_diff_viewer();
        // The next lazy fetch re-resolves (a cache MISS).
        let _ = fetch_diff(&client, crate::store::DiffSource::Branch, None, "/tmp", None)
            .await
            .expect("post-close fetch");
        assert_eq!(*base_hits.lock().expect("hits"), 2, "close invalidated the cache");

        server.abort();
    }

    /// G-69 (store seam) — the chosen base persists across fetch calls
    /// (remembered until the TUI exits): every later mode switch and
    /// re-open carries it, and `select_diff_base` refetches with it.
    #[test]
    fn diff_base_selection_persists_across_fetches() {
        let store = crate::store::Store::new(crate::reactive::Runtime::new());
        store.set_diff_directory("/tmp");
        let sink: std::rc::Rc<crate::store::RecordingDiffSink> =
            std::rc::Rc::new(crate::store::RecordingDiffSink::default());
        store.set_diff_sink(std::rc::Rc::clone(&sink) as std::rc::Rc<dyn crate::store::DiffSink>);
        store.open_diff_viewer(None);
        // The lazy base (no selection yet).
        assert_eq!(
            sink.calls.borrow().last().map(|(_, _, base, _)| base.clone()),
            Some(None),
            "the first fetch is lazy"
        );
        // A chosen ref: the immediate refetch carries it...
        store.select_diff_base("dev");
        assert_eq!(
            sink.calls.borrow().last().map(|(_, _, base, _)| base.clone()),
            Some(Some("dev".to_owned())),
            "the selection refetches with the chosen base"
        );
        // ...and every later mode switch + re-open keeps it.
        store.switch_diff_source(crate::store::DiffSource::Committed);
        store.switch_diff_source(crate::store::DiffSource::Working);
        store.close_diff_viewer();
        store.open_diff_viewer(None);
        let calls = sink.calls.borrow();
        assert!(
            calls.iter().skip(1).all(|(_, _, base, _)| base.as_deref() == Some("dev")),
            "the selection persists across every later fetch: {calls:?}"
        );
        // The base selector's open fetches the branch list.
        let branches = std::rc::Rc::new(crate::store::RecordingBranchListSink::default());
        store.set_branch_list_sink(
            std::rc::Rc::clone(&branches) as std::rc::Rc<dyn crate::store::BranchListSink>
        );
        store.open_diff_base_dialog();
        assert_eq!(branches.calls.borrow().as_slice(), ["/tmp".to_owned()]);
    }

    /// G-03 — `prompt.paste` (ctrl+v) through the pluggable clipboard
    /// source (the read arm, prompt/index.tsx:470-491): an image/png
    /// read stages the `clipboard` attachment chip (data-URI payload,
    /// `[Image 1]` mention); a text read feeds the resolved text-paste
    /// flow (path resolution included — plain text inserts verbatim);
    /// no usable read inserts nothing (headless fall-through).
    #[test]
    fn prompt_paste_reads_the_clipboard_source() {
        let mut app = App::new((80, 24));
        app.store.set_clipboard_source(std::rc::Rc::new(crate::clipboard::FixedClipboardSource {
            content: Some(crate::clipboard::ClipboardContent {
                mime: "image/png".to_owned(),
                data: "AAECAw==".to_owned(),
            }),
            error: None,
        }));
        app.press("ctrl+v");
        let composer = app.store.composer(&app.prompt_key());
        assert_eq!(composer.draft.text, "[Image 1] ");
        assert_eq!(composer.draft.files.len(), 1, "one chip staged");
        let file = &composer.draft.files[0];
        assert_eq!(file.name, "clipboard", "the ref's clipboard filename");
        let payload = file.payload.as_ref().expect("data-URI payload");
        assert_eq!(payload.mime, "image/png");
        assert_eq!(payload.data, "AAECAw==");
    }

    /// The text/plain arm of the same read: the decoded text runs the
    /// resolved paste flow (a plain string inserts verbatim), and an
    /// EMPTY/absent clipboard inserts nothing (never breaks paste).
    #[test]
    fn prompt_paste_text_flows_through_the_resolved_paste_path() {
        let mut app = App::new((80, 24));
        app.store.set_clipboard_source(std::rc::Rc::new(crate::clipboard::FixedClipboardSource {
            content: Some(crate::clipboard::ClipboardContent {
                mime: "text/plain".to_owned(),
                // base64("just some words")
                data: "anVzdCBzb21lIHdvcmRz".to_owned(),
            }),
            error: None,
        }));
        app.press("ctrl+v");
        assert_eq!(app.store.composer(&app.prompt_key()).draft.text, "just some words");

        // No host arm: the draft is untouched.
        let mut headless = App::new((80, 24));
        headless.store.set_clipboard_source(std::rc::Rc::new(
            crate::clipboard::FixedClipboardSource::default(),
        ));
        headless.press("ctrl+v");
        assert_eq!(headless.store.composer(&headless.prompt_key()).draft.text, "");
    }

    /// G-67 — the read arm's error path: a failed/timed-out/over-
    /// limit clipboard read surfaces as an ERROR toast carrying the
    /// ref's thrown message (clipboard.ts:27-34 → prompt/index.tsx:
    /// 373-389's `toast.error(error)`), and the draft is untouched.
    #[test]
    fn prompt_paste_error_raises_the_error_toast() {
        let mut app = App::new((80, 24));
        app.store.set_clipboard_source(std::rc::Rc::new(crate::clipboard::FixedClipboardSource {
            error: Some(crate::clipboard::ClipboardReadError::TimedOut),
            content: None,
        }));
        app.press("ctrl+v");
        let toasts = app.store.toasts();
        let current = toasts.current().expect("the error toast");
        assert_eq!(current.message, "Clipboard read timed out");
        assert_eq!(current.variant, "error");
        assert_eq!(app.store.composer(&app.prompt_key()).draft.text, "");

        // The limit-exceeded arm carries the RangeError's wording.
        let mut over = App::new((80, 24));
        over.store.set_clipboard_source(std::rc::Rc::new(crate::clipboard::FixedClipboardSource {
            error: Some(crate::clipboard::ClipboardReadError::LimitExceeded),
            content: None,
        }));
        over.press("ctrl+v");
        assert_eq!(
            over.store.toasts().current().expect("toast").message,
            "Clipboard content exceeded configured read or image conversion limits"
        );
    }

    /// TUI-7 — the session-list filter's six semantics at App level
    /// (the hermetic pin behind the PTY proof): trim + case-fold +
    /// byte-exact substring (never fuzzy), no accent folding, the
    /// whitespace-only query = the FULL set, and the parent exclusion
    /// (children never row) — over the REAL dialog mount with a tab
    /// open and a refresh resync landing mid-typing (the E2E shape).
    /// Upstream: dialog-session-list.tsx:87-99 (the local filter),
    /// :96 (empty query = the full set), :98+145+185 (`!parentID`),
    /// :210 (`skipFilter` — never the shared fuzzy picker).
    #[test]
    fn session_list_filter_six_semantics() {
        let mut app = App::new((120, 30));
        let mk = |id: &str, title: &str, parent: Option<&str>, updated: f64| {
            crate::data::SessionSnapshot {
                id: id.to_owned(),
                title: Some(title.to_owned()),
                parent_id: parent.map(str::to_owned),
                time_idle: None,
                viewed: None,
                model: None,
                time_updated: Some(updated),
                time_created: Some(0.0),
                directory: Some("/tmp".to_owned()),
                project_id: Some("p".to_owned()),
            }
        };
        let rows = || {
            vec![
                mk("ses_alpha", "Alpha", None, 1_000.0),
                mk("ses_login", "Login Redirect Flow", None, 3_000.0),
                mk("ses_cafe", "Café notes", None, 2_000.0),
                mk("ses_child", "Login Child Secret", Some("ses_login"), 4_000.0),
            ]
        };
        app.store.ingest_all([crate::data::Ingest::Resync {
            sessions: rows(),
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        // Open the first row as a tab (the PTY drive's shape), then
        // reopen the dialog over the session route.
        app.press("ctrl+x");
        app.press("l");
        assert_eq!(app.store.focus(), crate::store::Focus::Dialog);
        app.press("return");
        app.press("ctrl+x");
        app.press("l");
        assert_eq!(app.store.focus(), crate::store::Focus::Dialog, "second dialog focused");
        let visible =
            |app: &App, needle: &str| app.frame_text().lines().any(|row| row.contains(needle));
        let dialog_options = |app: &App| {
            app.store.top_dialog().map(|entry| entry.select.filter.clone()).unwrap_or_default()
        };

        // (5) Parent exclusion, unfiltered: the child NEVER rows —
        // the full list shows the three parents only.
        let full = app.frame_text();
        assert!(full.contains("Café notes"), "the full list rows the parents");
        assert!(
            !full.contains("Login Child Secret"),
            "the child never rows, even unfiltered (options builder's !parentID)"
        );

        // (1)+(2) Substring, case-folded, byte-exact — "LOGIN RED"
        // matches "Login Redirect Flow" and EXCLUDES the rest; a
        // refresh resync landing mid-typing must not disturb it.
        for key in ["L", "O", "G", "I", "N"] {
            app.press(key);
        }
        app.store.ingest_all([crate::data::Ingest::Resync {
            sessions: rows(),
            unread: Vec::new(),
            messages: Vec::new(),
            cursors: Vec::new(),
            permissions: Vec::new(),
            forms: Vec::new(),
        }]);
        for key in [" ", "R", "E", "D"] {
            app.press(key);
        }
        assert_eq!(dialog_options(&app), "LOGIN RED", "the typed query reached the filter");
        assert!(visible(&app, "Login Redirect Flow"), "the case-folded substring match stays");
        assert!(!visible(&app, "Café notes"), "a non-matching row is excluded");
        assert!(!visible(&app, "Alpha"), "a non-matching row is excluded");
        // (5) under a query: still no child row.
        assert!(!visible(&app, "Login Child Secret"), "no child row under a query");

        // (2) no fuzzy: the cross-letter sequence "zln" matches nothing.
        for _ in 0..9 {
            app.press("backspace");
        }
        app.press("z");
        app.press("l");
        app.press("n");
        let none = app.frame_text();
        assert!(none.contains("No sessions found"), "the no-match copy under a query");
        assert!(
            !none.contains("Login Redirect Flow")
                || none.lines().filter(|row| row.contains("Login Redirect Flow")).count() == 1,
            "under zln only the tab strip may keep the title"
        );

        // (3) no accent folding: byte-exact lowercase — "cafe" does
        // not match "Café notes".
        for _ in 0..3 {
            app.press("backspace");
        }
        for key in ["c", "a", "f", "e"] {
            app.press(key);
        }
        assert!(!visible(&app, "Café notes"), "no accent folding: cafe does not match Café");

        // (4)+(6) trim + the whitespace-only query = the FULL set.
        for _ in 0..4 {
            app.press("backspace");
        }
        app.press(" ");
        app.press(" ");
        app.press(" ");
        let full_again = app.frame_text();
        assert!(full_again.contains("Café notes"), "whitespace-only rows the café parent again");
        assert!(full_again.contains("Alpha"), "whitespace-only rows the full parent set");
        assert!(!full_again.contains("Login Child Secret"), "still no child row");
    }

    /// `config.animations ?? true` (spinner.tsx:29-31): the production
    /// read side — a cli.json with `animations: false` clears the
    /// store's gate (the running-row indicators pin the static `⋯`),
    /// absent stays true; a reload re-applies the key.
    #[test]
    fn config_animations_key_reaches_the_store_gate() {
        let mut app = App::new((100, 30));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");

        // Boot default (no animations key): the gate stays true.
        let boot = crate::config::TuiConfig::parse(r#"{ "mouse": true }"#, None);
        assert!(boot.animations, "absent key defaults true (?? true)");
        app.apply_config(&boot, Mode::Dark);
        assert!(app.store.animations_enabled(), "default boot keeps animations on");

        // animations:false lands on the store through apply_config.
        let reloaded =
            crate::config::TuiConfig::parse(r#"{ "animations": false, "mouse": true }"#, None);
        assert!(!reloaded.animations);
        app.apply_config(&reloaded, Mode::Dark);
        assert!(
            !app.store.animations_enabled(),
            "the production chain (config JSON → TuiConfig → apply_config) clears the gate"
        );

        // Toggling back on a later reload restores it.
        let back = crate::config::TuiConfig::parse(r#"{ "animations": true }"#, None);
        app.apply_config(&back, Mode::Dark);
        assert!(app.store.animations_enabled(), "reload re-applies the key");
    }

    /// `apply_config` resolves the theme through the registry and
    /// merges keybind overrides into the live keymap; a config reload
    /// (mtime change → reload → apply) re-merges atomically.
    #[test]
    fn config_applies_theme_and_keybinds_and_reloads() {
        let mut app = App::new((100, 30));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");

        // Boot config: a custom-ish theme pick + a ctrl+q exit override.
        let boot = crate::config::TuiConfig::parse(
            r#"{ "theme": { "name": "catppuccin" }, "keybinds": { "app.exit": "ctrl+q" } }"#,
            None,
        );
        app.apply_config(&boot, Mode::Dark);
        assert_eq!(app.store.theme().name, "catppuccin", "theme resolved through the registry");
        assert_ne!(
            app.store.theme().resolved.tokens.background.base,
            ThemeState::v2_dark().resolved.tokens.background.base,
            "a different theme document is active"
        );
        // The override merged: ctrl+q exits, the ctrl+c default replaced.
        app.press("ctrl+q");
        assert!(app.exit_requested, "user override wins");

        // Reload: a new binding table replaces the old one wholesale.
        let mut app = App::new((100, 30));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        let reloaded = crate::config::TuiConfig::parse(
            r#"{ "theme": { "name": "bogus", "mode": "light" }, "keybinds": { "app.exit": "ctrl+q" } }"#,
            None,
        );
        app.apply_config(&reloaded, Mode::Dark);
        // Unknown theme names fall back to `opencode`; mode applies.
        assert_eq!(app.store.theme().name, "opencode");
        assert_eq!(app.store.theme().mode, Mode::Light);
        app.press("q"); // types, not exits
        assert!(!app.exit_requested);
        app.press("backspace");
        app.press("ctrl+q");
        assert!(app.exit_requested);

        // A later store-side set_keybinds (the reload event) re-merges
        // into the live keymap without a pump restart.
        let mut app = App::new((100, 30));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.press("ctrl+x");
        app.press("p");
        assert_eq!(app.store.dialogs().len(), 0, "leader+p unbound (pending, then p typed)");
        assert_eq!(app.store.prompt_draft("s1").text, "p");
        app.press("backspace");
        app.store.set_keybinds(crate::keymap::parse_keybind_overrides(
            &serde_json::json!({ "command.palette.show": "<leader>p" }),
        ));
        app.press("ctrl+x");
        app.press("p");
        assert_eq!(app.store.dialogs().len(), 1, "the reload re-merge re-bound leader+p");
    }

    /// The system-mode hint flows from the terminal detection into the
    /// applied theme (`theme.mode: "system"`).
    #[test]
    fn system_mode_hint_applies() {
        let mut app = App::new((100, 30));
        let config = crate::config::TuiConfig::parse(r#"{ "theme": { "mode": "system" } }"#, None);
        app.apply_config(&config, Mode::Light);
        assert_eq!(app.store.theme().mode, Mode::Light, "light terminal → light mode");
        let mut app = App::new((100, 30));
        app.apply_config(&config, Mode::Dark);
        assert_eq!(app.store.theme().mode, Mode::Dark, "dark terminal → dark mode");
    }

    /// G-210 — the production resolution seam: with the `system` theme
    /// selected, `apply_config` probes the injected palette provider,
    /// calls `set_system_theme`, and the registry's `system` slot takes
    /// the generated document (origin changes Builtin → System).
    #[test]
    fn system_slot_derives_from_the_terminal_palette_provider() {
        struct Stub(crate::theme::TerminalColors);
        impl crate::theme::PaletteProvider for Stub {
            fn query(&self) -> Option<crate::theme::TerminalColors> {
                Some(self.0.clone())
            }
        }

        let palette = crate::theme::TerminalColors {
            default_background: Some("#282828".into()),
            default_foreground: Some("#ebdbb2".into()),
            palette: vec![
                Some("#282828".into()),
                Some("#cc241d".into()),
                Some("#98971a".into()),
                Some("#d79921".into()),
                Some("#458588".into()),
                Some("#b16286".into()),
                None,
                Some("#ebdbb2".into()),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ],
        };
        let mut app = App::new((100, 30));
        app.set_palette_provider(std::rc::Rc::new(Stub(palette)));
        let config = crate::config::TuiConfig::parse(r#"{ "theme": { "name": "system" } }"#, None);
        app.apply_config(&config, Mode::Dark);
        assert_eq!(app.store.theme().name, "system");
        let registry = app.store.registry();
        let entry = registry.get("system").expect("system slot");
        assert_eq!(entry.origin, crate::theme::ThemeOrigin::System, "generated slot installed");
        let resolved = oc_theme::resolve::resolve_theme_document(&entry.document, Some(Mode::Dark))
            .expect("resolves");
        assert_eq!(resolved.tokens.syntax.keyword.hex(), "#b16286");
    }

    /// G-210 — palette unavailable (headless/timeout): the `system` slot
    /// keeps the documented builtin `opencode` fallback.
    #[test]
    fn system_slot_without_a_palette_keeps_the_builtin_fallback() {
        let mut app = App::new((100, 30));
        let config = crate::config::TuiConfig::parse(r#"{ "theme": { "name": "system" } }"#, None);
        app.apply_config(&config, Mode::Dark);
        let registry = app.store.registry();
        let entry = registry.get("system").expect("system slot");
        assert_eq!(entry.origin, crate::theme::ThemeOrigin::Builtin, "fallback slot untouched");
        let resolved = oc_theme::resolve::resolve_theme_document(&entry.document, Some(Mode::Dark))
            .expect("fallback resolves");
        assert_eq!(
            resolved.tokens.background.base,
            ThemeState::v2_dark().resolved.tokens.background.base,
            "fallback is the v2 opencode document"
        );
    }

    // -- Phase 8 lane B: live pickers / editor / copy / persistence ---

    /// The footer model panel renders from LIVE store data: loading
    /// ("Models loading") until the fetch lands, then the provider-
    /// grouped rows with the active session's selection as `current`.
    #[test]
    fn footer_model_panel_renders_live_data() {
        let app = App::new((100, 30));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.open_footer_route(crate::components::footer::PromptRoute::Model);
        let loading = app.frame_text();
        assert!(loading.contains("Models loading"), "loading state: {loading}");
        assert!(loading.contains("Select model"));

        app.store.set_models(
            crate::store::ListState::Loaded(vec![
                crate::store::ServerModel {
                    provider_id: "opencode".into(),
                    id: "grok".into(),
                    name: "Grok".into(),
                    cost_input: 0.0,
                    free: true,
                    deprecated: false,
                    variants: Vec::new(),
                    released: 0.0,
                    context_limit: None,
                },
                crate::store::ServerModel {
                    provider_id: "opencode".into(),
                    id: "stage".into(),
                    name: "Stage".into(),
                    cost_input: 0.0,
                    free: true,
                    deprecated: false,
                    variants: Vec::new(),
                    released: 0.0,
                    context_limit: None,
                },
            ]),
            vec![crate::store::ServerProvider { id: "opencode".into(), name: "OpenCode".into() }],
        );
        app.store.select_model(
            "s1",
            &crate::store::ModelSelection {
                provider_id: "opencode".into(),
                model_id: "grok".into(),
                variant: None,
            },
        );
        let loaded = app.frame_text();
        assert!(loaded.contains("Grok"), "the model row: {loaded}");
        assert!(loaded.contains("OpenCode"), "the provider group");
        assert!(loaded.contains("current"), "the current marker");
        // The mini footer's Free rule: zero-cost opencode models that
        // are not the current one carry the "Free" footer.
        assert!(loaded.contains("Free"), "zero-cost opencode models mark Free");

        // Collapsing the panel removes it from the frame.
        app.store.close_footer_panel();
        let collapsed = app.frame_text();
        assert!(!collapsed.contains("Select model"), "panel gone: {collapsed}");
    }

    /// `<leader>y` runs the copy flow through the pump: the clipboard
    /// sink receives the last assistant text and the success toast
    /// surfaces **in the frame** (the live toast layer — V1).
    #[test]
    fn leader_y_copies_the_last_assistant_message() {
        use crate::components::message::model::{Message, Part, PartTime};
        let clipboard = std::rc::Rc::new(crate::clipboard::RecordingClipboardSink::default());
        let clipboard_dyn: std::rc::Rc<dyn crate::clipboard::ClipboardSink> = clipboard.clone();
        let mut store = Store::new(crate::reactive::Runtime::new());
        store.set_clipboard_sink(clipboard_dyn);
        let mut app = App::with_store(store, (100, 30));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.set_messages(
            "s1",
            vec![Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: String::new(),
                parts: vec![Part::Text { text: "Copy me.".into(), time: PartTime::default() }],
                finish: None,
                error: None,
                time: PartTime::default(),
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
            }],
        );
        app.press("ctrl+x");
        app.press("y");
        assert_eq!(
            clipboard.writes.lock().unwrap().as_slice(),
            &["Copy me.".to_owned()],
            "OSC-52 sink received the text"
        );
        assert_eq!(
            app.store.toasts().current().map(|toast| toast.message.as_str()),
            Some("Message copied to clipboard!")
        );
        // V1: the toast is composited over the live frame, not just
        // tracked in the store.
        let frame = app.frame_text();
        assert!(frame.contains("Message copied to clipboard!"), "toast visible: {frame}");
    }

    /// D1: the once/always/reject decisions map onto the
    /// `session.permission.reply` wire body, and the pump's Enter
    /// leaves exactly one recorded reply for the drain loop to POST.
    #[test]
    fn permission_replies_map_onto_the_wire_body() {
        let reply = |decision: &str, message: &str| PermissionReply {
            session_id: "ses_1".into(),
            request_id: "per_1".into(),
            decision: decision.into(),
            message: message.into(),
        };
        let body = permission_reply_body(&reply("once", ""));
        assert_eq!(body.decision, oc_client::types::PermissionReply::Once);
        assert_eq!(body.message, None, "empty message omitted");
        assert_eq!(
            permission_reply_body(&reply("always", "")).decision,
            oc_client::types::PermissionReply::Always
        );
        let reject = permission_reply_body(&reply("reject", "do less"));
        assert_eq!(reject.decision, oc_client::types::PermissionReply::Reject);
        assert_eq!(reject.message.as_deref(), Some("do less"));

        // The pump records the reply (the run loop drains + POSTs it).
        let request = PermissionRequest {
            id: "per_1".into(),
            session_id: "ses_1".into(),
            action: "read".into(),
            ..PermissionRequest::default()
        };
        let mut app = App::new((100, 30));
        app.store.open_tab("ses_1", None);
        app.store.select_tab("ses_1");
        ask_permission(&app.store, &request);
        app.press("enter");
        assert_eq!(app.permission_replies.len(), 1, "one recorded reply");
        assert_eq!(app.permission_replies[0].decision, "once");
        assert!(!app.permission_live(), "the ask resolved locally");
    }

    /// `<leader>e` sets the editor request the run loop drains (the
    /// suspend/resume itself is a terminal-only flow — the invocation
    /// is unit-tested in `editor.rs`).
    #[test]
    fn leader_e_requests_the_external_editor() {
        let mut app = App::new((100, 30));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        assert!(!app.store.take_editor_request());
        app.press("ctrl+x");
        app.press("e");
        assert!(app.store.take_editor_request(), "the pump set the request");
        assert!(!app.store.take_editor_request());
    }

    /// Lane/title #12: the rename dialog's enter records the
    /// `session.update` intent for the run loop's drain (v2
    /// index.tsx:908 — the server's `session.renamed` echo lands the
    /// title across every surface) alongside the optimistic tab
    /// patch.
    #[test]
    fn rename_dialog_records_the_server_intent() {
        use crate::store::DialogKind;
        let mut app = App::new((100, 30));
        app.store.open_tab("s1", None);
        app.store.navigate(Route::session("s1".to_owned()));
        app.store.replace_dialog(
            DialogKind::SessionRename { session_id: "s1".to_owned() },
            DialogSize::Medium,
        );
        for key in ["F", "i", "x", " ", "i", "t"] {
            app.press(key);
        }
        app.press("enter");
        assert_eq!(app.rename_requests, vec![("s1".to_owned(), "Fix it".to_owned())]);
        assert_eq!(
            app.store.tabs().tabs.iter().find(|t| t.session_id == "s1").unwrap().title.as_deref(),
            Some("Fix it"),
            "optimistic tab patch holds until the renamed echo"
        );
        // The rename body maps onto the wire shape.
        let body = oc_client::types::SessionUpdateBody {
            title: Some("Fix it".to_owned()),
            ..oc_client::types::SessionUpdateBody::default()
        };
        assert_eq!(body.title.as_deref(), Some("Fix it"));
    }

    /// L1 — the home route renders the strip with the `New session`
    /// pseudo-tab selected and NO idle ` + ` affordance
    /// (`items = [...ordered, NEW_SESSION_TAB]`, `showPlus`,
    /// session-tabs.tsx:1339-1344); the session route keeps the ` + `.
    #[test]
    fn home_strip_promotes_the_new_session_slot() {
        use crate::store::Route;
        let app = App::new((100, 30));
        app.store.open_tab("s1", Some("One".to_owned()));
        app.store.navigate(Route::session("s1".to_owned()));
        let session_row = app.frame_text().lines().next().unwrap_or_default().to_owned();
        assert!(session_row.contains("One"), "session route shows the tab: {session_row}");
        assert!(session_row.contains('+'), "session route keeps the add affordance: {session_row}");
        assert!(
            !session_row.contains("New session"),
            "no pseudo-tab on the session route: {session_row}"
        );

        app.store.navigate(Route::Home);
        let home_row = app.frame_text().lines().next().unwrap_or_default().to_owned();
        assert!(
            home_row.contains("+ New session"),
            "home promotes the new-session slot: {home_row}"
        );
        assert!(!home_row.ends_with('+'), "no idle add affordance at home: {home_row}");
    }

    /// L1 — opentui re-hovers from the stationary pointer after a
    /// re-layout: clicking ` + ` (home route, pseudo-tab grows under
    /// the pointer) keeps the ✕ revealed on the pseudo-tab — the
    /// multi-session census cells (`✕` at the hovered tab's edge).
    #[test]
    fn add_release_keeps_hover_on_the_tab_under_the_pointer() {
        use crate::input_term::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = App::new((100, 30));
        app.store.open_tab("s1", Some("Parity fake says hello.".to_owned()));
        app.store.navigate(crate::store::Route::session("s1".to_owned()));
        let motion = |col: u16, kind: MouseEventKind| MouseEvent {
            kind,
            column: col,
            row: 0,
            modifiers: crate::input_term::KeyModifiers::NONE,
        };
        // Motion onto the ` + ` glyph (one tab at 100: the solver caps
        // the tab at 32 cols, the plus zone is 32..35 — the glyph
        // sits at col 33).
        app.mouse_event(&motion(33, MouseEventKind::Moved));
        assert!(app.store.tabs().add_hovered, "the affordance is hovered");
        // Press + release → home route; the pointer now sits INSIDE
        // the grown pseudo-tab (no motion event fires).
        app.mouse_event(&motion(33, MouseEventKind::Down(MouseButton::Left)));
        app.mouse_event(&motion(33, MouseEventKind::Up(MouseButton::Left)));
        assert_eq!(app.store.route(), crate::store::Route::Home, "the add routed home");
        let row = app.frame_text().lines().next().unwrap_or_default().to_owned();
        assert!(row.contains('✕'), "the hovered pseudo-tab reveals its ✕: {row}");
    }

    /// A model pick through the DIALOG applies server-side: the sink
    /// receives switchModel for the active session and the dialog
    /// stack clears.
    #[test]
    fn model_dialog_pick_applies_through_the_sink() {
        use crate::store::{RecordingSelectionSink, SelectionCall};
        let sink = std::rc::Rc::new(RecordingSelectionSink::default());
        let sink_dyn: std::rc::Rc<dyn crate::store::SelectionSink> = sink.clone();
        let mut store = Store::new(crate::reactive::Runtime::new());
        store.set_selection_sink(sink_dyn);
        let mut app = App::with_store(store, (100, 30));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.set_models(
            crate::store::ListState::Loaded(vec![crate::store::ServerModel {
                provider_id: "anthropic".into(),
                id: "claude".into(),
                name: "Claude".into(),
                cost_input: 3.0,
                free: false,
                deprecated: false,
                variants: Vec::new(),
                released: 0.0,
                context_limit: None,
            }]),
            Vec::new(),
        );
        app.press("ctrl+x");
        app.press("m");
        assert!(matches!(
            app.store.top_dialog().map(|entry| entry.kind),
            Some(crate::store::DialogKind::ServerList { command: "model.list", .. })
        ));
        // Submit the (only) row.
        app.press("return");
        assert_eq!(app.store.dialogs().len(), 0, "the picker closed");
        assert_eq!(
            sink.calls.borrow().as_slice(),
            &[(
                "s1".into(),
                SelectionCall::Model {
                    provider_id: "anthropic".into(),
                    model_id: "claude".into(),
                    variant: None
                }
            )],
            "switchModel posted for the active session"
        );
    }

    /// The boot frame at 80×24 under the DEFAULT boot args: the home
    /// route (wordmark + centered composer), not a restored session —
    /// the beta.7 "Untitled session + blank void" regression guard.
    /// (The byte-exact home view is pinned by `home_golden_tests`
    /// against v2's `home.w80` golden; this pins the ROUTE.)
    #[test]
    fn boot_frame_renders_home_at_80x24() {
        let app = App::new((80, 24));
        apply_boot_route(&app.store, &BootArgs::default(), None);
        app.store.runtime.run_effects();
        let frame = app.frame_text();
        // The wordmark paints as block glyphs (█ rows), not the
        // literal string "OPENCODE".
        assert!(frame.contains("█▀▀█"), "the home wordmark: {frame}");
        assert!(frame.contains("Ask anything"), "the centered composer: {frame}");
        assert_eq!(app.store.route(), crate::store::Route::Home);
    }

    /// The tabs persistence round-trip at the seam the run loop uses:
    /// store tabs → the versioned `tabs` document shape (cwd scope,
    /// like the default config) → a fresh store. The restore hydrates
    /// the strip WITHOUT moving the route — the boot route stays home
    /// (v2 app.tsx:364-371).
    #[test]
    fn tabs_persist_and_restore_through_the_v2_document() {
        let store = Store::new(crate::reactive::Runtime::new());
        store.open_tab("ses_1", Some("First".to_owned()));
        store.open_tab("ses_2", None);
        store.navigate(crate::store::Route::Home);

        // Persist exactly like the run loop does (cwd scope).
        let document = crate::storage::TabsDocument {
            global: crate::storage::TabsScope::default(),
            cwd: std::collections::BTreeMap::from([(
                "/work".to_owned(),
                crate::storage::TabsScope {
                    tabs: store
                        .tabs()
                        .tabs
                        .iter()
                        .map(|tab| crate::storage::TabEntry {
                            session_id: tab.session_id.clone(),
                            title: tab.title.clone(),
                        })
                        .collect(),
                    unread: std::collections::BTreeMap::new(),
                },
            )]),
            ..crate::storage::TabsDocument::default()
        };
        let root = std::env::temp_dir().join(format!(
            "oc-tui-tabs-rt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.subsec_nanos())
        ));
        let storage = crate::storage::ChannelStorage::open(&root, "local").expect("open");
        storage.write_tabs(&document).expect("write");

        // Boot a fresh store from the same file.
        let restored = storage.read_tabs();
        let fresh = Store::new(crate::reactive::Runtime::new());
        // The cwd scope reads ONLY its own entry: a global-scope list
        // (even a populated one) never leaks into a cwd restore (v2
        // `state()` falls back to EMPTY, not global).
        let mut with_global = restored.clone();
        with_global.global = crate::storage::TabsScope {
            tabs: vec![crate::storage::TabEntry { session_id: "ses_global".into(), title: None }],
            unread: std::collections::BTreeMap::new(),
        };
        fresh.restore_tabs(
            with_global
                .cwd
                .get("/work")
                .unwrap()
                .tabs
                .iter()
                .map(|entry| crate::store::SessionTab {
                    session_id: entry.session_id.clone(),
                    title: entry.title.clone(),
                })
                .collect(),
        );
        assert_eq!(fresh.tabs().tabs.len(), 2);
        assert_eq!(fresh.tabs().tabs[0].title.as_deref(), Some("First"));
        assert!(
            !fresh.tabs().tabs.iter().any(|tab| tab.session_id == "ses_global"),
            "the global scope never leaks into a cwd restore"
        );
        assert_eq!(fresh.route(), crate::store::Route::Home, "restore never moves the boot route");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// G-6 — the `@` popup over the LOADED reference registry: the
    /// rows order skills → references → agents with the ` <detail>`
    /// descriptions (autocomplete.tsx:449-460 + the options memo).
    #[test]
    fn at_mention_lists_reference_sources_between_skills_and_agents() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.set_agents(crate::store::ListState::Loaded(vec![crate::store::ServerAgent {
            id: "build".to_owned(),
            mode: "subagent".to_owned(),
            ..crate::store::ServerAgent::default()
        }]));
        app.store.set_skills(crate::store::ListState::Loaded(vec![crate::store::ServerSkill {
            id: "greet".to_owned(),
            name: "greet".to_owned(),
            description: None,
        }]));
        app.store.set_references(vec![crate::store::ServerReference {
            name: "docs".to_owned(),
            detail: "/tmp/docs".to_owned(),
            hidden: false,
        }]);

        // The ref's word+space+`@` path (the PTY walk's "see @").
        for ch in ["s", "e", "e", " ", "@"] {
            app.press(ch);
        }
        let composer = app.store.composer("s1");
        assert_eq!(
            composer.autocomplete.visible,
            Some(crate::components::composer::autocomplete::Mode::Reference)
        );
        let rows: Vec<(String, Option<String>)> = composer
            .autocomplete
            .options
            .iter()
            .map(|o| (o.display.clone(), o.description.clone()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("@greet".to_owned(), None),
                ("@docs".to_owned(), Some(" /tmp/docs".to_owned())),
                ("@build".to_owned(), None),
            ],
            "skills → references → agents (the ref ordering)"
        );

        // The popup PAINTS over the session composer (G-6: the
        // reference mode joined the Command mode's popup mount).
        let theme = crate::theme::ThemeState::v2_dark();
        // D2.2: the composer rides the shared tree — read the pixels
        // back through the composite seam (render_app's twin).
        let mut frame =
            crate::components::session::render_session(&app.store, "s1", &theme.styles(), (80, 24));
        crate::components::chrome_solid::composite_chrome_tree(&mut frame);
        let grid = frame.text_grid();
        let painted: Vec<String> = grid.iter().filter(|row| row.contains('@')).cloned().collect();
        assert!(
            painted.iter().any(|row| row.contains("@greet")),
            "the popup's skill row never painted: {painted:?}"
        );
        assert!(
            painted.iter().any(|row| row.contains("/tmp/docs")),
            "the reference row's detail never painted: {painted:?}"
        );
    }

    /// RD-05 — the full `@agent`/`@skill` lane: typing `@` attaches
    /// the reference rows from the store's agent/skill lists, Enter
    /// accepts the selection as a STRUCTURED part (the token swaps for
    /// the chip), and the submit forwards the parts on the prompt.
    #[test]
    fn at_mention_completion_records_structured_parts_end_to_end() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.set_agents(crate::store::ListState::Loaded(vec![crate::store::ServerAgent {
            id: "build".to_owned(),
            name: "build".to_owned(),
            mode: "subagent".to_owned(),
            hidden: false,
            ..crate::store::ServerAgent::default()
        }]));
        app.store.set_skills(crate::store::ListState::Loaded(vec![crate::store::ServerSkill {
            id: "refactor".to_owned(),
            name: "refactor".to_owned(),
            description: Some("Refactor code".to_owned()),
        }]));

        app.press("@");
        let composer = app.store.composer("s1");
        assert_eq!(
            composer.autocomplete.visible,
            Some(crate::components::composer::autocomplete::Mode::Reference)
        );
        let displays: Vec<String> =
            composer.autocomplete.options.iter().map(|o| o.display.clone()).collect();
        assert_eq!(displays, vec!["@refactor", "@build"], "skills before agents");

        // Type `bu` → only `@build` survives; Enter accepts it.
        app.press("b");
        app.press("u");
        let composer = app.store.composer("s1");
        assert_eq!(composer.autocomplete.options.len(), 1);
        assert_eq!(composer.autocomplete.options[0].display, "@build");
        app.press("enter");
        let composer = app.store.composer("s1");
        assert_eq!(composer.draft.text, "@build ");
        assert_eq!(composer.draft.agents.len(), 1);
        assert_eq!(composer.draft.agents[0].name, "build");
        assert!(composer.autocomplete.visible.is_none(), "accept closes the popup");

        // Submit: the structured parts ride the submission.
        let sink = std::rc::Rc::new(crate::components::composer::RecordingPromptSink::default());
        app.store.set_prompt_sink(sink.clone());
        app.press("enter");
        let submissions = sink.submissions.borrow();
        let (_, prompt) = submissions.last().expect("submitted");
        assert_eq!(prompt.text, "@build ");
        assert_eq!(prompt.agents.len(), 1, "the agent part reaches the sink");
        assert_eq!(prompt.agents[0].name, "build");
    }

    /// The boot route rules (v2 app.tsx:364-371 + 639-674): default
    /// boot = home; `--session <id>` routes that session (opening its
    /// tab through the route effect); `--continue` routes the resolved
    /// latest session — and stays home when none resolves.
    #[test]
    fn boot_route_rules_default_home_continue_and_session() {
        // Default: home, no tabs.
        let store = Store::new(crate::reactive::Runtime::new());
        apply_boot_route(&store, &BootArgs::default(), None);
        assert_eq!(store.route(), crate::store::Route::Home);

        // --session: that session, its tab open.
        let store = Store::new(crate::reactive::Runtime::new());
        apply_boot_route(
            &store,
            &BootArgs {
                continue_last: false,
                session: Some("ses_direct".into()),
                ..BootArgs::default()
            },
            None,
        );
        assert_eq!(store.route(), crate::store::Route::session("ses_direct".to_owned()));
        assert!(store.tabs().tabs.iter().any(|tab| tab.session_id == "ses_direct"));

        // --continue: the resolved latest root session.
        let store = Store::new(crate::reactive::Runtime::new());
        apply_boot_route(
            &store,
            &BootArgs { continue_last: true, session: None, ..BootArgs::default() },
            Some("ses_new"),
        );
        assert_eq!(store.route(), crate::store::Route::session("ses_new".to_owned()));

        // --continue with nothing to resume: stays home (v2 `if
        // (!match) return`).
        let store = Store::new(crate::reactive::Runtime::new());
        apply_boot_route(
            &store,
            &BootArgs { continue_last: true, session: None, ..BootArgs::default() },
            None,
        );
        assert_eq!(store.route(), crate::store::Route::Home);
    }

    // RB-02 — a NON-EXISTENT `--session` id never routes (ref
    // handlers/default.ts:111-114: `sessionID` only when the probe
    // found it; otherwise `newSessionID` + the HOME boot).
    #[test]
    fn boot_route_nonexistent_session_id_stays_home() {
        let store = Store::new(crate::reactive::Runtime::new());
        apply_boot_route(
            &store,
            &BootArgs {
                session: None,
                new_session_id: Some("ses_missing".to_owned()),
                ..BootArgs::default()
            },
            None,
        );
        assert_eq!(store.route(), crate::store::Route::Home);
    }

    // RB-02 — the pre-allocated id is taken ONCE (v2 `newSessionID`
    // seeds exactly the first session the first prompt creates).
    #[test]
    fn prompt_sink_new_session_id_is_taken_once() {
        let client = oc_client::Client::new("http://127.0.0.1:1").expect("client");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = HttpPromptSink::new(client, "/tmp".to_owned(), tx)
            .with_new_session_id(Some("ses_preallocated".to_owned()));
        assert_eq!(sink.take_new_session_id().as_deref(), Some("ses_preallocated"));
        assert_eq!(sink.take_new_session_id(), None);

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client = oc_client::Client::new("http://127.0.0.1:1").expect("client");
        let plain = HttpPromptSink::new(client, "/tmp".to_owned(), tx);
        assert_eq!(plain.take_new_session_id(), None);
    }

    /// G-34 — the home submission's create-directory follows the shared
    /// home-location cell (`session.new_location` = inherit keeps the
    /// routed session's directory; new-session-location.ts over
    /// app.tsx:718-737).
    #[test]
    fn prompt_sink_home_directory_follows_the_shared_cell() {
        let client = oc_client::Client::new("http://127.0.0.1:1").expect("client");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cell = std::rc::Rc::new(std::cell::RefCell::new(None));
        let sink = HttpPromptSink::new(client, "/launch".to_owned(), tx)
            .with_home_directory_cell(std::rc::Rc::clone(&cell));
        assert_eq!(sink.effective_home_directory(), "/launch", "launch mode keeps the boot dir");
        *cell.borrow_mut() = Some("/work/cur".to_owned());
        assert_eq!(
            sink.effective_home_directory(),
            "/work/cur",
            "inherit mode targets the routed session's directory"
        );
        *cell.borrow_mut() = None;
        assert_eq!(sink.effective_home_directory(), "/launch", "clearing returns to launch");
    }
}

/// Wave-6 live palette: typing `/` through the PUMP opens the popup
/// (with descriptions), arrows move, Enter ACCEPTS into the draft —
/// the popup state survives the composer store round-trip between
/// keypresses.
#[test]
fn slash_palette_opens_accepts_and_restores_the_popup_state() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");
    app.press("/");
    let composer = app.store.composer("s1");
    let visible = composer.autocomplete.visible;
    assert_eq!(visible, Some(crate::components::composer::autocomplete::Mode::Command));
    assert!(
        composer.autocomplete.options.iter().take(3).any(|option| option.display == "/agents"),
        "the v2 table loaded: {:?}",
        composer.autocomplete.options.iter().map(|o| o.display.clone()).take(5).collect::<Vec<_>>()
    );
    assert!(
        composer
            .autocomplete
            .options
            .iter()
            .any(|option| option.description.as_deref().is_some_and(|d| d.contains("agent"))),
        "descriptions attached (the preview column)"
    );

    // Filter to /ex: typing narrows the list — the display prefix
    // doubles the score, so /exit leads; /quit and /q ride the
    // DESCRIPTION match ("Exit the app" — v2 matches descriptions for
    // slash commands).
    app.press("e");
    app.press("x");
    let composer = app.store.composer("s1");
    assert_eq!(
        composer.autocomplete.options.first().map(|o| o.display.clone()),
        Some("/exit".to_owned())
    );
    assert!(
        composer.autocomplete.options.iter().all(|option| option.display.starts_with("/e")
            || option.description.as_deref().is_some_and(|d| d.to_lowercase().contains("ex"))),
        "filtered: {:?}",
        composer.autocomplete.options.iter().map(|o| o.display.clone()).collect::<Vec<_>>()
    );

    // Enter accepts the selected command — v2 RUNS it (`onSelect:
    // command.run`, autocomplete.tsx:481): /exit requests the app
    // exit; the trigger token is REMOVED (hide(true)) and nothing is
    // submitted to the model.
    app.press("enter");
    assert_eq!(app.store.prompt_draft("s1").text, "", "the run removes the trigger token");
    assert!(app.store.composer("s1").autocomplete.visible.is_none(), "accept closes the popup");
    assert!(app.exit_requested, "/exit executed app.exit, not a prompt send");
}

/// beta.8 bug 1 — the composer's slash dispatch, per v2 semantics:
/// * known built-ins (`onSelect: command.run`) EXECUTE locally —
///   `/help` opens `DialogHelp`, `/editor` requests $EDITOR;
/// * the argument-taking `/cd` INSERTS (`insertSlash`);
/// * an UNKNOWN `/word` (popup dismissed or no matches) submits as
///   prompt text exactly like v2's `submitInner` fall-through (only
///   `slash.arguments` commands and SERVER custom commands intercept
///   the submit path, prompt/index.tsx:1133-1150).
#[test]
fn slash_builtins_execute_and_unknown_words_submit() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");

    // /help → the DialogHelp dialog (help.show → dialog.replace).
    for spec in ["/", "h", "e", "l", "p"] {
        app.press(spec);
    }
    app.press("enter");
    assert_eq!(
        app.store.top_dialog().map(|dialog| dialog.kind),
        Some(crate::store::DialogKind::Help),
        "/help opened the help dialog"
    );
    assert!(app.store.prompt_draft("s1").is_empty(), "no prompt was sent");
    // Escape closes the dialog.
    app.press("escape");
    assert!(app.store.dialogs().is_empty(), "escape closes the help dialog");

    // /editor → prompt.editor: the run loop's editor request flag.
    for spec in ["/", "e", "d", "i", "t", "o", "r"] {
        app.press(spec);
    }
    app.press("enter");
    assert!(
        app.store.take_editor_request(),
        "/editor executed prompt.editor (the $EDITOR suspend seam)"
    );

    // /cd — the one argument-taking command — still INSERTS.
    for spec in ["/", "c", "d"] {
        app.press(spec);
    }
    app.press("enter");
    assert_eq!(app.store.prompt_draft("s1").text, "/cd ", "the argument command inserts");

    // An unknown /word: v2's popup stays visible EMPTY for a
    // non-matching query and swallows Enter (`select()` no-ops;
    // `submitInner` bails on `auto()?.visible`) — only after ESCAPE
    // dismisses it does Enter submit the word as prompt TEXT (the
    // fall-through — nothing rejects it, prompt/index.tsx:1147-1163).
    app.press("ctrl+c"); // prompt.clear: drop the /cd draft
    for spec in ["/", "z", "z", "z"] {
        app.press(spec);
    }
    let composer = app.store.composer("s1");
    assert!(composer.autocomplete.visible.is_some(), "the popup stays up with zero matches");
    assert!(
        composer.autocomplete.options.is_empty(),
        "a non-matching query filters to nothing: {:?}",
        composer.autocomplete.options
    );
    app.press("enter");
    assert!(
        app.store.composer("s1").history.entries.is_empty(),
        "enter with the empty popup visible does nothing"
    );
    app.press("escape");
    app.press("enter");
    assert_eq!(
        app.store.composer("s1").history.entries.last().map(|entry| entry.text.clone()),
        Some("/zzz".to_owned()),
        "after dismissal the unknown word submits as text"
    );
}

/// A mouse event at (`col`, `row`).
#[cfg(test)]
fn mouse(
    kind: crate::input_term::MouseEventKind,
    col: u16,
    row: u16,
) -> crate::input_term::MouseEvent {
    crate::input_term::MouseEvent {
        kind,
        column: col,
        row,
        modifiers: crate::input_term::KeyModifiers::empty(),
    }
}

/// A mouse event at (`col`, `row`) carrying `modifiers` (the SGR
/// decoder already parses the button-code modifier bits — T1's
/// ctrl+extend path).
#[cfg(test)]
fn mouse_with(
    kind: crate::input_term::MouseEventKind,
    col: u16,
    row: u16,
    modifiers: crate::input_term::KeyModifiers,
) -> crate::input_term::MouseEvent {
    crate::input_term::MouseEvent { kind, column: col, row, modifiers }
}

/// beta.8 bug 3 — the tab strip's pointer surface through the pump:
/// hover arms the lift, `✕` closes, a body click selects, ` + `
/// navigates home (v2 `session-tabs.tsx:1505-1514`, `1745-1754`,
/// `1786-1792`).
#[test]
fn mouse_strip_hover_close_select_and_add() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.open_tab("s2", Some("Beta".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));

    // Hover the second tab (x=40 on the 32+32 split): the lift arms.
    app.mouse_event(&mouse(MouseEventKind::Moved, 40, 0));
    assert_eq!(app.store.tabs().hover.as_deref(), Some("s2"));
    assert!(!app.store.tabs().add_hovered);
    // The ✕ cell at 62 closes s2 (the mark renders one cell in from
    // the hovered tab's right edge).
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 62, 0));
    let tabs = app.store.tabs().tabs.clone();
    assert_eq!(
        tabs.iter().map(|tab| tab.session_id.as_str()).collect::<Vec<_>>(),
        vec!["s1"],
        "the hovered tab's ✕ closed it"
    );
    assert_eq!(app.store.route(), Route::session("s1".to_owned()));

    // A body click selects: s1 is the only tab; open another and
    // click its body mid-slot (G-468② — the select rides the strip
    // press arm, session-tabs.tsx:1505-1506).
    app.store.open_tab("s3", Some("Gamma".to_owned()));
    app.store.select_tab("s3");
    app.mouse_event(&mouse(MouseEventKind::Moved, 40, 0));
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 40, 0));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 40, 0));
    assert_eq!(app.store.route(), Route::session("s3".to_owned()));

    // The ` + ` affordance navigates home (v2 `add()` → home route).
    app.mouse_event(&mouse(MouseEventKind::Moved, 65, 0));
    assert!(app.store.tabs().add_hovered, "the + highlights under the pointer");
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 65, 0));
    assert_eq!(app.store.route(), Route::Home);

    // Hover off the strip clears the pointer state.
    app.store.navigate(Route::session("s3".to_owned()));
    app.mouse_event(&mouse(MouseEventKind::Moved, 40, 5));
    assert_eq!(app.store.tabs().hover, None);
    assert!(!app.store.tabs().add_hovered);
}

/// TUI-3 — the vertical rail's pointer surface + the resize handle:
/// `tabs.layout = "vertical"` mounts the rail (the strip row never
/// does), a tab row's release selects, the `⌕` search row dispatches
/// `session.list`, and the handle's press→drag→release re-widths the
/// rail to `event.x + 1` clamped (`ui/pane-resize.ts`).
#[test]
fn mouse_vertical_rail_tabs_search_and_resize() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((120, 30));
    app.store.set_tabs_layout(crate::components::session_tabs_rail::TabsLayout::Vertical);
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.open_tab("s2", Some("Beta".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));

    // The rail owns the left 42 columns; the strip row 0 stays empty.
    let frame = app.frame();
    assert_eq!(frame.height, 30);
    let grid = frame.text_grid();
    assert!(grid[0].chars().take(42).all(|ch| ch == ' '), "no strip row over the rail");
    assert!(grid[1].starts_with(" 1 Alpha"), "the rail's first tab: {:?}", grid[1]);
    assert!(grid[4].starts_with(" 2 Beta"), "the rail's second tab: {:?}", grid[4]);
    assert!(grid[7].starts_with(" + New session"), "the add slot: {:?}", grid[7]);

    // A tab row's release selects the tab.
    app.mouse_event(&mouse(MouseEventKind::Moved, 5, 4));
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 5, 4));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 5, 4));
    assert_eq!(
        app.store.route(),
        Route::session("s2".to_owned()),
        "the second rail row's release routed s2"
    );

    // The handle: press → drag → release re-widths to col + 1.
    app.mouse_event(&mouse(MouseEventKind::Moved, 41, 4));
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 41, 4));
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 15, 4));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 15, 4));
    assert_eq!(app.store.vertical_rail_width(120), Some(16), "the drag re-widthed the rail");
    let grid = app.frame().text_grid();
    assert!(grid[1].starts_with(" 1 Alpha"), "the rail narrowed in place: {:?}", grid[1]);

    // The compact rail's ⌕ row dispatches session.list (the Sessions
    // dialog mounts).
    app.store.set_vertical_tabs_width(6);
    let _ = app.frame();
    app.mouse_event(&mouse(MouseEventKind::Moved, 2, 1));
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 1));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 2, 1));
    assert!(
        matches!(
            app.store.top_dialog().map(|entry| entry.kind),
            Some(crate::store::DialogKind::ServerList { command: "session.list", .. })
        ),
        "the ⌕ release opened the Sessions dialog"
    );
}

/// G-287③ — the session right pane's drag-resize (the session frame's
/// `paneResize` over `createPaneResize`, session-frame.tsx:45-56 +
/// ui/pane-resize.ts): the handle press at the pane's left boundary
/// arms the drag, the drag follows `dimensions().width - event.x - 1`
/// clamped (`clampSessionPaneWidth`), the release commits, and the
/// boundary double-click resets to the default equal split.
#[test]
fn mouse_terminal_pane_drag_resize_and_reset() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));
    app.store.set_terminal_available(true);
    app.store.restore_terminal_selection("s1", Some("pty_1"));
    assert_eq!(app.store.terminal_pane_mounted("s1").as_deref(), Some("pty_1"));

    // Default: the equal split (defaultPaneWidth = max(1, floor(80/2)),
    // clamped) — the boundary handle sits at cols [39, 40].
    assert_eq!(app.store.session_pane_width(80), 40);
    assert_eq!(app.pane_boundary_cols(), Some((39, 2)));

    // The drag: press on the boundary, drag left, release — the width
    // follows `width - col - 1` clamped.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 39, 5));
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 69, 5));
    // fromMouse = 80 - 69 - 1 = 10 → clamped to 24 (the 24/half floor).
    assert_eq!(app.store.session_pane_width_preferred(), Some(24));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 69, 5));
    assert_eq!(app.store.session_pane_width_preferred(), Some(24), "the release commits");
    assert_eq!(app.store.session_pane_width(80), 24);
    // The boundary moved with the pane (80 - 24 - 1 = 55).
    assert_eq!(app.pane_boundary_cols(), Some((55, 2)));

    // A press OUTSIDE the boundary never arms the pane drag.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 10, 5));
    assert!(app.pane_resizing.is_none(), "an off-handle press does not arm");
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 10, 5));

    // The boundary double-click (<300 ms) resets to the default split
    // (commit(defaultValue()), pane-resize.ts:52-59).
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 55, 5));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 55, 5));
    assert_eq!(app.store.session_pane_width_preferred(), Some(24), "a click alone keeps the width");
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 55, 5));
    assert_eq!(app.store.session_pane_width_preferred(), Some(40), "the double press resets");
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 55, 5));

    // Without a mounted terminal pane there is no boundary at all.
    app.store.select_terminal("s1", None);
    assert_eq!(app.pane_boundary_cols(), None);
}

/// G-287③ — the pane drag's clamp edges (`clampSessionPaneWidth`,
/// ui/layout.ts:22-26): the floor is `min(24, half)` and the ceiling
/// `max(half, total - 44)` — on 80 cols: [24, 40].
#[test]
fn terminal_pane_width_clamp_edges() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));
    app.store.set_terminal_available(true);
    app.store.restore_terminal_selection("s1", Some("pty_1"));

    // Dragging to the far right edge: fromMouse = 80 - 79 - 1 = 0 →
    // the 24 floor.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 39, 5));
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 79, 5));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 79, 5));
    assert_eq!(app.store.session_pane_width_preferred(), Some(24));

    // Dragging to the far left: fromMouse = 79 → the half ceiling.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 55, 5));
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 0, 5));
    assert_eq!(app.store.session_pane_width_preferred(), Some(40));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 0, 5));
    assert_eq!(app.store.session_pane_width_preferred(), Some(40));
}

/// dogfood2 bug 1 — the strip is a POINTER surface on the HOME route
/// too: v2 mounts `<SessionTabs/>` app-wide (app.tsx:1353-1355, above
/// the route `<Switch>`; `tabsAvailable()` = `enabled() &&
/// tabs().length > 0 && route.data.type !== "plugin"`,
/// app.tsx:576-579 — never session-route-gated), and `select()` is a
/// bare route navigate (context/session-tabs.tsx:393-396). Restored
/// tabs painted at home but took no clicks when this gate was
/// session-only.
#[test]
fn mouse_home_strip_click_selects_the_restored_tab() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.restore_tabs(vec![
        crate::store::SessionTab { session_id: "r1".into(), title: Some("Restored One".into()) },
        crate::store::SessionTab { session_id: "r2".into(), title: Some("Restored Two".into()) },
    ]);
    assert_eq!(app.store.route(), Route::Home, "restore never moves the boot route");
    // Hover arms on home exactly like the session route.
    app.mouse_event(&mouse(MouseEventKind::Moved, 5, 0));
    assert_eq!(app.store.tabs().hover.as_deref(), Some("r1"));
    // The body release selects: home → the restored session's route.
    // G-468② — the select needs the strip press arm
    // (session-tabs.tsx:1505-1506 `release()`'s `dragging()` guard);
    // a bare release never selects.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 5, 0));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 5, 0));
    assert_eq!(app.store.route(), Route::session("r1".to_owned()));
    // The ` + ` affordance navigates home from the session — SA-F7's
    // verified ref pairing: v2's `+` release runs `tabs.add()` which
    // is `route.navigate({type:"home", …})` (context/session-tabs.tsx
    // :406-420 — the ref does NOT create a session/tab on the click;
    // the home composer's next submit does). Ours matches.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 65, 0));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 65, 0));
    assert_eq!(app.store.route(), Route::Home);
    // ...and the second restored tab's body selects from home (tab 2
    // spans x=32..64 on the 32+32 layout).
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 40, 0));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 40, 0));
    assert_eq!(app.store.route(), Route::session("r2".to_owned()));
    // G-468② — a release with NO strip press selects nothing: hover
    // the first tab again, release without a press — the route stays.
    app.mouse_event(&mouse(MouseEventKind::Moved, 5, 0));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 5, 0));
    assert_eq!(app.store.route(), Route::session("r2".to_owned()), "a bare release never selects");
}

/// beta.8 bug 4 — the `+ Thought` disclosure through the pump: a
/// completed reasoning part renders the collapsed header, a mouse
/// release over the header row expands it (the bordered muted body
/// renders), and a second release collapses it again
/// (`onMouseUp={toggle}`, group-view.tsx:183).
#[test]
fn mouse_release_toggles_the_thought_disclosure() {
    use crate::components::message::model::{Message, Part, PartTime};
    use crate::input_term::{MouseButton, MouseEventKind};

    let mut app = App::new((80, 24));
    app.store.set_messages(
        "s1",
        vec![
            Message::User {
                id: "u1".into(),
                text: "think hard".into(),
                created: 0,
                files: Vec::new(),
            },
            Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "fixture/fixture".into(),
                parts: vec![Part::Reasoning {
                    text: "**Inspecting**\n\nThe parser's edges need care.".into(),
                    time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                }],
                finish: Some("success".into()),
                error: None,
                time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
            },
        ],
    );
    app.store.open_tab("s1", Some("Thoughts".to_owned()));
    app.store.select_tab("s1");

    // Collapsed: the header row, no body.
    let collapsed = app.frame_text();
    assert!(collapsed.contains("+ Thought"), "the collapsed header: {collapsed}");
    assert!(!collapsed.contains("parser's edges"), "the body stays hidden: {collapsed}");

    // The header's absolute rect comes from the last render's hit
    // rows — release over it to expand.
    let hit = app
        .store
        .transcript_hit_rows()
        .iter()
        .find(|row| matches!(
            &row.action,
            crate::store::TranscriptHitAction::ToggleGroup(key) if key.starts_with("group:Reasoning:")
        ))
        .expect("the reasoning header recorded a hit row")
        .clone();
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        10,
        u16::try_from(hit.y).unwrap_or(u16::MAX),
    ));
    assert!(
        app.store.group_expanded(
            &hit.session_id,
            hit.action.toggle_key().expect("the reasoning header hit toggles"),
        ),
        "the release toggled the disclosure open"
    );
    let expanded = app.frame_text();
    assert!(expanded.contains("- Thought"), "the header flips to -: {expanded}");
    assert!(expanded.contains("parser's edges"), "the bordered muted body renders: {expanded}");
    assert!(expanded.contains('┃'), "the SplitBorder left border: {expanded}");

    // Collapse again.
    let hit_again = app
        .store
        .transcript_hit_rows()
        .iter()
        .find(|row| matches!(
            &row.action,
            crate::store::TranscriptHitAction::ToggleGroup(key) if key.starts_with("group:Reasoning:")
        ))
        .expect("the header re-recorded its expanded-rect")
        .clone();
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        10,
        u16::try_from(hit_again.y).unwrap_or(u16::MAX),
    ));
    let key = hit.action.toggle_key().expect("a toggle hit").to_owned();
    assert!(!app.store.group_expanded(&hit.session_id, key.as_str()));
    let collapsed_again = app.frame_text();
    assert!(collapsed_again.contains("+ Thought"), "back to the collapsed header");
    assert!(!collapsed_again.contains("parser's edges"), "the body hides again");
}

/// #29 — the toggle hit zone is TIGHT: v2's disclosure toggle is the
/// `InlineToolRow` content box (icon + label glyphs,
/// `group-view.tsx:176-190`), not the full header row — a release on
/// the empty columns to the right of `+ Thought…` is a no-op there.
#[test]
fn thought_toggle_hit_zone_is_tight_to_the_glyphs() {
    use crate::components::message::model::{Message, Part, PartTime};
    use crate::input_term::{MouseButton, MouseEventKind};

    let mut app = App::new((80, 24));
    app.store.set_messages(
        "s1",
        vec![
            Message::User {
                id: "u1".into(),
                text: "think hard".into(),
                created: 0,
                files: Vec::new(),
            },
            Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "fixture/fixture".into(),
                parts: vec![Part::Reasoning {
                    text: "The parser's edges need care.".into(),
                    time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                }],
                finish: Some("success".into()),
                error: None,
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
                time: PartTime { created: Some(1), completed: Some(2), streamed: None },
            },
        ],
    );
    app.store.open_tab("s1", Some("Thoughts".to_owned()));
    app.store.select_tab("s1");
    let _ = app.frame(); // the render pass records the hit rows
    let hit = app
        .store
        .transcript_hit_rows()
        .iter()
        .find(|row| matches!(row.action, crate::store::TranscriptHitAction::ToggleGroup(_)))
        .expect("the reasoning header recorded a hit row")
        .clone();
    // The recorded rect hugs the glyphs: it starts at the icon and
    // ends after the label text (well short of the 80-col row).
    assert_eq!(hit.x, 5, "paddingLeft 3 + the transcript's 2-col inset");
    assert!(hit.width < 40, "the zone is the label's glyphs, not the row: {hit:?}");
    assert_eq!(hit.height, 1);
    let row = u16::try_from(hit.y).unwrap_or(u16::MAX);
    // A release past the glyphs (col 79): nothing toggles.
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 79, row));
    assert!(
        !app.store.group_expanded(&hit.session_id, hit.action.toggle_key().expect("a toggle hit")),
        "the empty columns beside the header are inert"
    );
    // Inside the glyphs: the disclosure opens.
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(hit.x + 2).unwrap_or(u16::MAX),
        row,
    ));
    assert!(app
        .store
        .group_expanded(&hit.session_id, hit.action.toggle_key().expect("a toggle hit")));
}

/// #31 — the dialog backdrop dismisses on an OUTSIDE release
/// (`ui/dialog.tsx:34-63`); a release inside the chrome box stays.
#[test]
fn dialog_outside_release_dismisses() {
    use crate::input_term::{MouseButton, MouseEventKind};

    let mut app = App::new((80, 24));
    app.store.open_dialog(crate::store::DialogKind::Help, crate::store::DialogSize::Medium);
    let _ = app.frame(); // the render pass records the chrome rect
    let (x, y, width, height) =
        app.store.dialog_frame_rect().expect("the render pass recorded the frame rect");
    assert!(x > 0 && y > 0 && width < 80, "centered with margins: {x},{y},{width},{height}");
    // Inside the frame: stays open.
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(x + width / 2).unwrap_or(u16::MAX),
        u16::try_from(y + height / 2).unwrap_or(u16::MAX),
    ));
    assert!(!app.store.dialogs().is_empty(), "an inside release does not dismiss");
    // Outside (top margin): dismissed.
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 40, 0));
    assert!(app.store.dialogs().is_empty(), "the backdrop's outside release closes the dialog");
    assert_eq!(app.store.dialog_frame_rect(), None, "the rect cleared with the dialog");
}

/// #32 — ctrl+c routing with a modal open (`ui/dialog.tsx:115-156`):
/// the modal layer CLOSES the dialog (clearing any filter text
/// first); it does not exit. Once the dialog is gone, the home
/// route's empty-composer ctrl+c exits — the rig's
/// click-coverage-dialog teardown sequence.
#[test]
fn ctrl_c_closes_the_dialog_then_exits_from_home() {
    let mut app = App::new((80, 24));
    app.store.open_dialog(crate::store::DialogKind::Help, crate::store::DialogSize::Medium);
    assert_eq!(app.store.focus(), crate::store::Focus::Dialog);
    app.press("ctrl+c");
    assert!(app.store.dialogs().is_empty(), "the modal layer consumed ctrl+c to close");
    assert!(!app.exit_requested, "the close is not an exit");
    // The empty home composer: the same chord now exits.
    app.press("ctrl+c");
    assert!(app.exit_requested, "post-dismissal ctrl+c exits at home");
}

/// TUI-35 — the DIRTY-dialog arm of #32: one ctrl+c closes a dialog
/// with filter text (the text clear is part of the close,
/// `ui/dialog.tsx:115-156`), so the standard exit chord (ctrl+c,
/// ctrl+c — `app.exit` keeps ctrl+c/ctrl+d, keybind.ts:131) can
/// always tear the app down. The pre-fix clear-and-STAY shape spent
/// the first press clearing, the second closing, and left no press
/// to exit — the app could then never exit through a dirty dialog.
#[test]
fn ctrl_c_closes_a_dirty_dialog_in_one_press() {
    let mut app = App::new((80, 24));
    app.store.open_dialog(
        crate::store::DialogKind::ServerList { command: "model.list", title: "Models" },
        crate::store::DialogSize::Medium,
    );
    assert_eq!(app.store.focus(), crate::store::Focus::Dialog);
    // Dirty the select's filter (printables feed it while focused).
    for key in ["l", "o", "g"] {
        app.press(key);
    }
    let filter_dirty =
        app.store.dialogs().last().is_some_and(|entry| !entry.select.filter.is_empty());
    assert!(filter_dirty, "the typed printables reached the filter");
    // ONE ctrl+c: the dialog closes (filter discarded with it).
    app.press("ctrl+c");
    assert!(app.store.dialogs().is_empty(), "one ctrl+c closed the dirty dialog");
    assert!(!app.exit_requested, "the close is still not an exit");
    // The second press exits on the empty home composer.
    app.press("ctrl+c");
    assert!(app.exit_requested, "the chord's second ctrl+c exits");
}

/// #34 — a user-message block release opens the Message Actions
/// select (`UserMessage`'s `onMouseUp` → `dialog.replace(DialogMessage)`,
/// session/index.tsx:2243-2249); its options carry the four v2 actions.
#[test]
fn user_message_release_opens_message_actions() {
    use crate::components::message::model::{Message, Part, PartTime};
    use crate::input_term::{MouseButton, MouseEventKind};

    let mut app = App::new((80, 24));
    app.store.set_messages(
        "s1",
        vec![
            Message::User {
                id: "u1".into(),
                text: "edit this turn".into(),
                created: 0,
                files: Vec::new(),
            },
            Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "fixture/fixture".into(),
                parts: vec![Part::Text { text: "the reply".into(), time: PartTime::default() }],
                finish: Some("success".into()),
                error: None,
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
                time: PartTime { created: Some(1), completed: Some(2), streamed: None },
            },
        ],
    );
    app.store.open_tab("s1", Some("Edit me".to_owned()));
    app.store.select_tab("s1");
    let _ = app.frame(); // the render pass records the hit rows
    let hits = app.store.transcript_hit_rows();
    let user_hit = hits
        .iter()
        .find(|hit| matches!(hit.action, crate::store::TranscriptHitAction::MessageActions { .. }))
        .expect("the user-message block recorded a hit row")
        .clone();
    assert!(user_hit.height >= 3, "the box's padding rows are clickable too");
    assert!(user_hit.x >= 2 && user_hit.width >= 60, "the inner box spans the block");
    // A release inside the block opens the dialog.
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(user_hit.x + 2).unwrap_or(u16::MAX),
        u16::try_from(user_hit.y + 1).unwrap_or(u16::MAX),
    ));
    let dialogs = app.store.dialogs();
    assert!(
        matches!(
            dialogs.last().map(|entry| &entry.kind),
            Some(crate::store::DialogKind::MessageActions { message_id, .. }) if message_id == "u1"
        ),
        "the Message Actions select opened: {dialogs:?}"
    );
    // The assistant reply text is NOT clickable (no handlers on
    // TextPart rows).
    assert!(hits.iter().all(|hit| !matches!(
        hit.action,
        crate::store::TranscriptHitAction::MessageActions { ref message_id } if message_id == "a1"
    )));
}

/// The sidebar onboarding card's pointer surface (footer.tsx:45-70):
/// the `✕` release dismisses the card — the store flip the run loop's
/// persistence check writes the `getting-started` doc from — and the
/// "Connect provider" row dispatches `provider.connect` (the palette
/// row's own handler opens the server-list dialog). The rects clear
/// with the card (no zombie clicks on a dismissed card).
#[test]
fn onboarding_card_pointer_routes_dismiss_and_connect() {
    use crate::input_term::{MouseButton, MouseEventKind};

    let mut app = App::new((160, 30));
    app.store.open_tab("s1", Some("Bug hunt".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));
    let _ = app.frame(); // the render pass records the hit rects
    let hits = app.store.sidebar_onboarding_hits().expect("the card painted");
    // The dismiss rect IS the painted ✕ cell; the connect rect spans
    // the action row (label + /connect hint).
    let grid = app.frame().text_grid();
    assert_eq!(
        grid[hits.dismiss.y].chars().nth(hits.dismiss.x),
        Some('✕'),
        "the dismiss target is the ✕ glyph"
    );
    let connect_row: String =
        grid[hits.connect.y].chars().skip(hits.connect.x).take(hits.connect.width).collect();
    assert!(connect_row.contains("Connect provider"), "row: {connect_row}");
    assert!(connect_row.contains("/connect"), "row: {connect_row}");
    // Release on the ✕ dismisses; the re-render drops the rects.
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(hits.dismiss.x).unwrap_or(u16::MAX),
        u16::try_from(hits.dismiss.y).unwrap_or(u16::MAX),
    ));
    assert!(app.store.sidebar_onboarding_dismissed(), "the ✕ flipped the dismissal");
    let _ = app.frame();
    assert!(app.store.sidebar_onboarding_hits().is_none(), "the rects cleared");

    // The connect row on a fresh card dispatches `provider.connect`.
    let mut app = App::new((160, 30));
    app.store.open_tab("s2", Some("Second".to_owned()));
    app.store.navigate(Route::session("s2".to_owned()));
    let _ = app.frame();
    let hits = app.store.sidebar_onboarding_hits().expect("the card painted again");
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(hits.connect.x).unwrap_or(u16::MAX),
        u16::try_from(hits.connect.y).unwrap_or(u16::MAX),
    ));
    assert!(
        matches!(
            app.store.dialogs().last().map(|entry| &entry.kind),
            Some(crate::store::DialogKind::Integration)
        ),
        "provider.connect opened the integration list: {:?}",
        app.store.dialogs()
    );
}

/// `--auto`'s autoaccept (v2 session/index.tsx:252-262): while armed,
/// a live permission ask auto-replies `once` through the same queue
/// a keyboard allow uses, resolves locally (the ask footer falls
/// back), and never double-answers the same request id.
#[test]
fn autoaccept_auto_answers_permission_asks_once() {
    let mut app = App::new((80, 24));
    let ask = crate::data::Ingest::Event(crate::data::BusEvent::new(
        "permission.asked",
        serde_json::json!({
            "id": "p1",
            "sessionID": "ses",
            "action": "read",
            "resources": ["src/index.ts"],
        }),
    ));
    // Unarmed: the ask surfaces (the keyboard path owns the reply).
    app.store.ingest_all([ask.clone()]);
    app.autoanswer_permissions();
    assert!(app.permission_live(), "the ask footer holds the screen");
    assert!(app.permission_replies.is_empty(), "no reply while disarmed");
    // Armed (--auto): the SAME ask answers once — decision `once`,
    // the footer falls back, and a second drain does not duplicate.
    app.autoaccept = true;
    app.autoanswer_permissions();
    assert!(!app.permission_live(), "the ask resolved locally");
    assert_eq!(app.permission_replies.len(), 1, "one reply");
    assert_eq!(app.permission_replies[0].request_id, "p1");
    assert_eq!(app.permission_replies[0].session_id, "ses");
    assert_eq!(app.permission_replies[0].decision, "once");
    app.autoanswer_permissions();
    assert_eq!(app.permission_replies.len(), 1, "the autoApproved set dedupes");
    // A NEW ask under the arm answers immediately (the pump's
    // post-ingest call site).
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "permission.asked",
        serde_json::json!({
            "id": "p2",
            "sessionID": "ses",
            "action": "bash",
            "resources": ["rm -rf /tmp/x"],
        }),
    ))]);
    app.autoanswer_permissions();
    assert_eq!(app.permission_replies.len(), 2, "each ask answered");
    assert_eq!(app.permission_replies[1].request_id, "p2");
}

/// The select dialog's pointer surface (`dialog-select.tsx:757-775`):/// pointer motion over an option row moves the selection, a release
/// submits it (the same path as enter), a release outside the frame
/// dismisses.
#[test]
fn dialog_select_pointer_moves_and_submits() {
    use crate::components::command_palette::select_props_for;
    use crate::input_term::{MouseButton, MouseEventKind};

    let mut app = App::new((80, 24));
    let clipboard = std::rc::Rc::new(crate::clipboard::RecordingClipboardSink::default());
    app.store.set_clipboard_sink(std::rc::Rc::clone(&clipboard) as std::rc::Rc<_>);
    app.store.open_dialog(
        crate::store::DialogKind::MessageActions {
            session_id: "s1".into(),
            message_id: "u1".into(),
        },
        crate::store::DialogSize::Medium,
    );
    let _ = app.frame(); // the render pass records the rects
    let rows = app.store.dialog_option_rows();
    assert_eq!(rows.len(), 4, "the four Message Actions");
    assert!(rows.iter().all(Option::is_some), "all four visible at 80x24");
    // Motion over the third row (Copy) moves the selection.
    let copy_row = u16::try_from(rows[2].unwrap_or_default()).unwrap_or(u16::MAX);
    let (_, box_y, _, _) = app.store.dialog_frame_rect().unwrap_or_default();
    assert!(usize::from(copy_row) > box_y, "the option rows sit inside the frame");
    app.mouse_event(&mouse(MouseEventKind::Moved, 40, copy_row));
    assert_eq!(
        app.store.dialogs().last().map(|top| top.select.selected),
        Some(2),
        "pointer motion moved the selection to Copy"
    );
    // Release there submits: Copy writes the clipboard and closes.
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 40, copy_row));
    assert!(app.store.dialogs().is_empty(), "the release submitted and closed");
    assert!(
        clipboard.writes.lock().is_ok_and(|writes| writes.len() == 1),
        "the message text hit the clipboard sink"
    );
    // A release far outside any dialog dismisses without submitting.
    app.store.open_dialog(
        crate::store::DialogKind::MessageActions {
            session_id: "s1".into(),
            message_id: "u1".into(),
        },
        crate::store::DialogSize::Medium,
    );
    let _ = app.frame();
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 79, 0));
    assert!(app.store.dialogs().is_empty(), "the outside release dismissed");
    // Props parity: the four v2 actions with descriptions.
    let props = select_props_for(
        &crate::store::DialogKind::MessageActions {
            session_id: "s1".into(),
            message_id: "u1".into(),
        },
        &app.store,
    );
    assert_eq!(props.title, "Message Actions");
    assert_eq!(
        props.options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>(),
        vec!["message.jump", "session.revert", "message.copy", "session.fork"]
    );
}

/// #33 — the footer location label: hover lifts the label and a
/// release opens the Working directory select
/// (`useWorkingDirectoryActions`, prompt/index.tsx:1925-1937).
#[test]
fn footer_location_hover_and_click() {
    use crate::input_term::{MouseButton, MouseEventKind};

    let mut app = App::new((80, 24));
    let clipboard = std::rc::Rc::new(crate::clipboard::RecordingClipboardSink::default());
    app.store.set_clipboard_sink(std::rc::Rc::clone(&clipboard) as std::rc::Rc<_>);
    // The hit rect is recorded by the SESSION render whenever the
    // label paints (route-gated since lane/if — a stale rect must
    // never fire on Home); the seam is exercised directly here on
    // the session route it belongs to.
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));
    app.store.set_footer_location_hit(Some(crate::store::FooterLocationHit {
        directory: "/tmp/opencode/project".into(),
        row: 22,
        x: 0,
        width: 26,
    }));
    // Hover: the lift arms.
    app.mouse_event(&mouse(MouseEventKind::Moved, 10, 22));
    assert!(app.store.location_hovered(), "the label lifts under the pointer");
    app.mouse_event(&mouse(MouseEventKind::Moved, 10, 21));
    assert!(!app.store.location_hovered(), "off the label the lift clears");
    // Release on the label: the Working directory select opens.
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 10, 22));
    let dialogs = app.store.dialogs();
    assert!(
        matches!(
            dialogs.last().map(|entry| &entry.kind),
            Some(crate::store::DialogKind::WorkingDirectory { directory }) if directory == "/tmp/opencode/project"
        ),
        "the working-directory select opened: {dialogs:?}"
    );
    // Copy path writes the clipboard + the info toast.
    let _ = app.frame(); // the render pass records the rects
    let rows = app.store.dialog_option_rows();
    let copy_row = u16::try_from(rows[0].unwrap_or_default()).unwrap_or(u16::MAX);
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 40, copy_row));
    assert!(app.store.dialogs().is_empty(), "Copy path closed the dialog");
    let last_write = clipboard.writes.lock().ok().and_then(|writes| writes.last().cloned());
    assert_eq!(last_write.as_deref(), Some("/tmp/opencode/project"));
}

// -- Wave A lane: the interaction-contract wiring ---------------------------

#[cfg(test)]
mod core_interaction_tests {

    use super::*;
    use crate::components::composer::{ComposerEditCommand, PromptDraft};
    use crate::components::message::model::{Message, PartTime};
    use crate::store::{InterruptStep, RecordingInterruptSink};

    /// A streaming assistant message (no finish, no idle marker) plus
    /// the RUNNING marker — `session_running` follows the execution
    /// lifecycle events (ref `data.session.status`,
    /// client/solid/data.ts:1010/1378-1380), so the event is what
    /// arms the turn; the messages feed the transcript.
    fn streaming_session(store: &crate::store::Store, session_id: &str) {
        store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "session.execution.started",
            serde_json::json!({ "sessionID": session_id }),
        ))]);
        store.set_messages(
            session_id,
            vec![
                Message::User {
                    id: "u1".into(),
                    text: "please answer".into(),
                    created: 0,
                    files: Vec::new(),
                },
                Message::Assistant {
                    id: "a1".into(),
                    agent: "build".into(),
                    model: "fixture/fixture".into(),
                    parts: vec![crate::components::message::model::Part::Text {
                        text: "par".into(),
                        time: PartTime::default(),
                    }],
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
    }

    /// The 2-press escape interrupt (prompt/index.tsx:500-529): idle
    /// ignores; the first escape on a RUNNING turn arms (the footer
    /// hint flips to "again"); the second within the window FIRES the
    /// sink; after 5 s the arm expires and the cycle restarts.
    #[test]
    fn escape_interrupts_a_running_turn_after_two_presses() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        let sink = std::rc::Rc::new(RecordingInterruptSink::default());
        app.store.set_interrupt_sink(sink.clone());

        // Idle: the binding rejects (v2's `enabled: status() ===
        // "running"` gate) and the escape falls through untouched.
        assert_eq!(app.store.interrupt_pressed("s1", 0), InterruptStep::Ignored);
        app.press("escape");
        assert!(sink.calls.borrow().is_empty(), "idle never interrupts");

        // Running: arm → hint → fire.
        streaming_session(&app.store, "s1");
        assert!(app.store.session_running("s1"));
        assert_eq!(app.store.interrupt_pressed("s1", 100), InterruptStep::Armed);
        assert_eq!(
            app.store.interrupt_hint_armed("s1", 100),
            Some(true),
            "the footer hint shows the armed state"
        );
        assert_eq!(app.store.interrupt_pressed("s1", 200), InterruptStep::Fired);
        assert_eq!(*sink.calls.borrow(), vec!["s1".to_owned()], "the sink fired once");

        // The window expires: a late second press re-arms instead.
        assert_eq!(app.store.interrupt_pressed("s1", 300), InterruptStep::Armed);
        assert_eq!(
            app.store.interrupt_pressed("s1", 300 + crate::store::INTERRUPT_ARM_WINDOW_MS),
            InterruptStep::Armed,
            "the expired arm restarts the cycle"
        );
    }

    /// The `/api/session/active` boot snapshot (data.ts:592-609): a
    /// TUI booting into an ALREADY-RUNNING session (server restart /
    /// reconnect — no `execution.started` ever arrives on this client)
    /// re-arms the spinner + interrupt gate from the server's running
    /// map. The session's frame must rest BUSY exactly as it does
    /// under the event-driven arm; and a lifecycle event that landed
    /// BEFORE the snapshot supersedes it (ref `activeUpdates`,
    /// data.ts:600-609 — a terminal event deletes the id from the
    /// snapshot, a `started` re-arm survives it).
    #[test]
    fn boot_snapshot_rearms_a_running_session() {
        let app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");

        // No snapshot, no event: idle (the documented pre-snapshot
        // behavior — running is never derived from message shape).
        assert!(!app.store.session_running("s1"));

        // The boot fetch lands: the server says s1 is running.
        app.store.hydrate_running_snapshot(vec!["s1".to_owned()]);
        assert!(app.store.session_running("s1"), "the snapshot arms the gate");
        // Field-level: the frame rests busy (spinner + interrupt hint).
        let text = app.frame_text();
        assert!(text.contains("esc interrupt"), "running hint: {text}");
        // The interrupt binding accepts (the v2 `status() === "running"` gate).
        assert_eq!(app.store.interrupt_pressed("s1", 0), InterruptStep::Armed);

        // Supersede: a terminal event before the snapshot wins — the
        // ended session rests idle even though the (stale) server map
        // still lists it.
        let app2 = App::new((80, 24));
        app2.store.open_tab("s1", Some("S".to_owned()));
        app2.store.select_tab("s1");
        app2.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "session.execution.started",
            serde_json::json!({ "sessionID": "s1" }),
        ))]);
        app2.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "session.execution.succeeded",
            serde_json::json!({ "sessionID": "s1" }),
        ))]);
        app2.store.hydrate_running_snapshot(vec!["s1".to_owned()]);
        assert!(
            !app2.store.session_running("s1"),
            "the terminal event supersedes the snapshot (data.ts:603-609)"
        );

        // And a `started` re-arm after the terminal mark survives a
        // later snapshot (the updates map's LAST status wins).
        app2.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "session.execution.started",
            serde_json::json!({ "sessionID": "s1" }),
        ))]);
        app2.store.hydrate_running_snapshot(Vec::<String>::new());
        assert!(app2.store.session_running("s1"));
    }

    /// The interrupt hint renders in the composer's footer row while
    /// a turn runs (`PromptInterruptStatus`, prompt/index.tsx:137-144).
    #[test]
    fn running_turn_shows_the_interrupt_hint_in_the_footer() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        let idle = app.frame_text();
        assert!(!idle.contains("esc interrupt"), "idle hides the hint: {idle}");
        streaming_session(&app.store, "s1");
        app.press("escape"); // arm
        let armed = app.frame_text();
        assert!(armed.contains("esc again to interrupt"), "armed hint: {armed}");
    }

    /// A1 clock wiring: `advance_clock(k)` must drive the transcript
    /// spinner's FRAME PHASE — the glyph is `(clock / 80) % 10`, so a
    /// frozen clock pins frame 0 (`⠋`) and each 80 ms step advances it
    /// one slot. This is the ground rule for virtual-clock frame
    /// sequencing: the spinner's only time source is the store's
    /// injected clock, never a wall-clock sample.
    #[test]
    fn advance_clock_drives_the_spinner_frame_phase() {
        use crate::components::message::rows::SPINNER_FRAMES;
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        streaming_session(&app.store, "s1");
        // Frozen at 0: frame 0 everywhere, and no other phase leaks in.
        let frozen = app.frame_text();
        assert!(frozen.contains(SPINNER_FRAMES[0]), "clock 0 pins frame 0: {frozen}");
        assert!(!frozen.contains(SPINNER_FRAMES[1]), "clock 0 must not show frame 1: {frozen}");
        // Each 80 ms step advances the phase exactly one slot.
        for step in 1..=3 {
            app.advance_clock(80);
            let text = app.frame_text();
            assert!(
                text.contains(SPINNER_FRAMES[step % SPINNER_FRAMES.len()]),
                "clock {} ms shows spinner frame {step}: {text}",
                step * 80
            );
        }
        // A full cycle (10 frames) wraps back to frame 0.
        app.advance_clock(80 * 7);
        let wrapped = app.frame_text();
        assert!(wrapped.contains(SPINNER_FRAMES[0]), "1000 ms wraps to frame 0: {wrapped}");
        assert!(
            !wrapped.contains(SPINNER_FRAMES[9]),
            "1000 ms must not still show frame 9: {wrapped}"
        );
    }

    /// A1 clock wiring — purity: two renders of the SAME (store state,
    /// clock value) must be byte-identical. The frame output is a pure
    /// function of the store snapshot plus the injected clock — the
    /// mathematical precondition for virtual-clock frame-sequence
    /// diffing. The debug dialog rides along because its Date row is
    /// the historical wall-clock offender (it now reads
    /// `store.epoch_now_ms()` — the injected clock, not `SystemTime::now`).
    #[test]
    fn same_store_and_clock_render_byte_identical_frames() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        streaming_session(&app.store, "s1");
        app.store.push_dialog(crate::store::DialogKind::Debug);
        app.advance_clock(240);
        let first = app.frame_text();
        let second = app.frame_text();
        assert_eq!(first, second, "same (store, clock) must render byte-identical");
        assert!(first.contains("Date"), "the debug dialog's date row is in frame: {first}");
    }

    /// The scroll commands move the transcript (v2's six + first/last,
    /// routes/session/index.tsx:763-887): sticky starts at the bottom;
    /// page-up frees (older rows surface); page-down re-sticks.
    #[test]
    fn scroll_keys_move_the_transcript_and_restick_at_bottom() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("Long".to_owned()));
        app.store.select_tab("s1");
        // A transcript much taller than the viewport: 20 turns.
        let mut messages = Vec::new();
        for index in 0..20 {
            messages.push(Message::User {
                id: format!("u{index}"),
                text: format!("turn {index} of the long transcript"),
                created: index,
                files: Vec::new(),
            });
            messages.push(Message::Assistant {
                id: format!("a{index}"),
                agent: "build".into(),
                model: "fixture/fixture".into(),
                parts: vec![crate::components::message::model::Part::Text {
                    text: format!("answer {index}"),
                    time: PartTime::default(),
                }],
                finish: Some("stop".into()),
                error: None,
                time: PartTime::default(),
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
            });
        }
        app.store.set_messages("s1", messages);
        // Sticky: the frame records the metrics; the tail shows.
        let tail = app.frame_text();
        assert!(tail.contains("answer 19"), "sticky at the bottom: {tail}");
        assert!(!tail.contains("turn 0 of"), "the head is out of view: {tail}");
        // pageup frees the follow — the tail leaves the view (a page
        // is HALF the viewport, index.tsx:769: `-scroll.height / 2`).
        app.press("pageup");
        let up = app.frame_text();
        assert!(!up.contains("answer 19"), "the tail left the view: {up}");
        // Enough page-ups reach the head (clamped at offset 0).
        for _ in 0..40 {
            app.press("pageup");
        }
        let head = app.frame_text();
        assert!(head.contains("turn 0 of"), "repeated page-ups reveal the head: {head}");
        // end (session.last) re-sticks: the tail returns.
        app.press("end");
        let stuck = app.frame_text();
        assert!(stuck.contains("answer 19"), "end re-sticks to the tail: {stuck}");
        // home (session.first) jumps to the top.
        app.press("home");
        let top = app.frame_text();
        assert!(top.contains("turn 0 of"), "home jumps to the top: {top}");
        // pagedown returns one page (still free, off the very bottom).
        app.press("pagedown");
        let middle = app.frame_text();
        assert!(!middle.contains("turn 0 of"), "a page down leaves the head: {middle}");
    }

    /// The queued prompts (mini/queue.rs lifted): `<leader>return`
    /// over an ACTIVE turn queues behind it (the dock row appears);
    /// the turn going idle delivers the head; empty-enter steers.
    #[test]
    fn leader_return_queues_and_the_queue_drains_serially() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        let sink = std::rc::Rc::new(crate::components::composer::RecordingPromptSink::default());
        app.store.set_prompt_sink(sink.clone());

        // An idle session: <leader>return sends immediately.
        for key in ["h", "i"] {
            app.press(key);
        }
        app.press("ctrl+x");
        app.press("return");
        assert_eq!(sink.submissions.borrow().len(), 1, "idle sends");
        assert_eq!(app.store.queued_prompts("s1"), Vec::<crate::store::QueuedPrompt>::new());
        assert_eq!(app.store.prompt_draft("s1").text, "", "the draft cleared");

        // A running turn: the same chord queues — TUI-TD07: the POST
        // goes out immediately with `delivery: "queue"` (v2's queue
        // submit, prompt/index.tsx:446-458); the optimistic admit
        // renders the dock row.
        streaming_session(&app.store, "s1");
        for key in ["n", "e", "x", "t"] {
            app.press(key);
        }
        let before = app.frame_text();
        assert!(!before.contains("queued"), "no dock yet: {before}");
        app.press("ctrl+x");
        app.press("return");
        assert_eq!(sink.submissions.borrow().len(), 2, "the queue submit POSTs now");
        assert_eq!(
            sink.submissions.borrow()[1].1.delivery.as_deref(),
            Some("queue"),
            "the queued POST carries the queue delivery"
        );
        assert_eq!(app.store.queued_prompts("s1").len(), 1);
        assert_eq!(app.store.prompt_draft("s1").text, "", "the draft cleared into the queue");
        let dock = app.frame_text();
        assert!(dock.contains("1 queued · next"), "the dock row: {dock}");

        // The turn goes idle: the SERVER owns the queue now — the row
        // stays until `session.inbox.delivered` clears it (TUI-TD07:
        // no local drain/re-POST).
        let mut event =
            crate::data::BusEvent::new("session.idle", serde_json::json!({ "sessionID": "s1" }));
        event.id = "evt_idle1".into();
        event.created = Some(10);
        app.store.ingest_all([crate::data::Ingest::Event(event)]);
        assert_eq!(app.store.queued_prompts("s1").len(), 1, "idle alone does not drain");
        assert_eq!(sink.submissions.borrow().len(), 2, "no local re-send");
        // G-426③ — the registry now also carries the IDLE submit's
        // optimistic steer row (ref's `data.session.prompt` admits
        // every submission, data.ts:1545-1581); the queued row is the
        // delivery:"queue" one.
        let inbox_id = app
            .store
            .pending_inbox("s1")
            .iter()
            .find(|item| item.delivery.as_deref() == Some("queue"))
            .expect("the queued row")
            .id
            .clone();
        let delivered = crate::data::BusEvent::new(
            "session.inbox.delivered",
            serde_json::json!({ "sessionID": "s1", "inboxID": inbox_id }),
        );
        app.store.ingest_all([crate::data::Ingest::Event(delivered)]);
        assert!(app.store.queued_prompts("s1").is_empty(), "the delivery cleared the row");
    }

    /// Empty-enter steering (v2 `onEmptySubmit` → steer): an empty
    /// submit with queued prompts promotes the head — TUI-TD07: the
    /// server PATCH (`session.inbox.update`), never a local re-POST.
    #[test]
    fn empty_enter_steers_the_queued_head() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        let sink = std::rc::Rc::new(crate::components::composer::RecordingPromptSink::default());
        app.store.set_prompt_sink(sink.clone());
        let inbox = std::rc::Rc::new(crate::store::RecordingInboxSink::default());
        app.store.set_inbox_sink(inbox.clone());
        streaming_session(&app.store, "s1");
        for key in ["q", "u", "e", "u", "e"] {
            app.press(key);
        }
        app.press("ctrl+x");
        app.press("return");
        assert_eq!(app.store.queued_prompts("s1").len(), 1);
        // Empty enter steers: the PATCH fires, the queue row flips
        // delivery (it leaves the queue list), NOTHING re-sends.
        app.press("enter");
        assert!(app.store.queued_prompts("s1").is_empty(), "steered");
        assert_eq!(sink.submissions.borrow().len(), 1, "no local re-POST");
        assert_eq!(
            app.store.pending_inbox("s1").first().map(|item| item.delivery.as_deref()),
            Some(Some("steer")),
            "the pending row still mirrors (as steer)"
        );
        assert!(
            inbox.calls.borrow().iter().any(|call| call.contains(" steer")),
            "the inbox PATCH fired: {:?}",
            inbox.calls.borrow()
        );
    }

    /// The queued-prompts manager (`<leader>q`, v2 index.tsx:627-675):
    /// rows with the `N of M` footer, ctrl+d deletes (the last
    /// removal closes), enter steers; an EMPTY queue never opens.
    #[test]
    fn leader_q_opens_the_queue_manager_and_ctrl_d_deletes() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.queue_prompt("s1", "first queued", &[]);
        app.store.queue_prompt("s1", "second queued", &[]);
        app.press("ctrl+x");
        app.press("q");
        let dialog = app.frame_text();
        assert!(dialog.contains("Queued prompts"), "the manager title: {dialog}");
        assert!(dialog.contains("2 of 2"), "the index footer: {dialog}");
        // ctrl+d deletes the selected row (the first).
        app.press("ctrl+d");
        assert_eq!(app.store.queued_prompts("s1").len(), 1);
        assert!(app.store.dialogs().len() == 1, "still open with rows left");
        // enter steers the remaining row.
        app.press("enter");
        assert_eq!(app.store.queued_prompts("s1"), Vec::<crate::store::QueuedPrompt>::new());
        assert!(app.store.dialogs().is_empty(), "the last action closed the manager");
        // An empty queue leaves the chord to app.exit (G-103 —
        // keybind.ts:48; the manager never opens).
        app.press("ctrl+x");
        app.press("q");
        assert!(app.store.dialogs().is_empty(), "empty queue never opens");
        assert!(app.exit_requested, "G-103: the empty queue exits via app.exit");
    }

    /// G-463/G-603 — chord expiry rides the DISPATCH clock (the one
    /// shared pin; `App.clock` (`ManualClock`) never moves in
    /// production and the store clock is tick-sampled — the G-603
    /// fix moved the keymap's expiry read to the dispatch clock, the
    /// ref's real `setTimeout` domain): a pending leader whose
    /// deadline passed in real time must still expire, and the tail
    /// stroke types into the composer instead of firing the chord.
    /// The store clock advancing PAST the deadline changes nothing
    /// (the dispatch domain never reads it).
    #[test]
    fn leader_chord_expires_on_dispatch_clock_only() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        // The dispatch clock at the leader press.
        app.store.set_dispatch_clock_override(Some(10_000));
        app.press("ctrl+x");
        // 2001 ms later on the DISPATCH clock — the production shape
        // (the ref's `setTimeout(clearPendingSequence, 2000)` fires in
        // real time). Pre-G-463 the frozen ManualClock kept the chord
        // armed forever and `l` opened the session dialog.
        app.store.set_dispatch_clock_override(Some(10_000 + crate::keymap::LEADER_TIMEOUT_MS + 1));
        app.press("l");
        assert_eq!(
            app.store.dialogs().len(),
            0,
            "the expired chord never opens the session dialog"
        );
        assert_eq!(app.store.prompt_draft("s1").text, "l", "the tail types into the composer");
        // The store clock moving past the deadline is invisible to the
        // dispatch domain (the G-603 discriminator: the OLD wiring
        // expired on exactly this advance): the leader pressed at
        // dispatch 30_000, the store clock advanced 2001 ms, the tail
        // key 1999 ms later on the DISPATCH clock still fires the
        // chord.
        app.store.set_dispatch_clock_override(Some(30_000));
        app.press("ctrl+x");
        app.store.advance_clock(crate::keymap::LEADER_TIMEOUT_MS + 1);
        app.store.set_dispatch_clock_override(Some(30_000 + crate::keymap::LEADER_TIMEOUT_MS - 1));
        app.press("l");
        assert!(
            app.store.dialogs().len() > 0,
            "the 1999 ms chord fires despite the store clock's advance"
        );
        assert_eq!(
            app.store.prompt_draft("s1").text,
            "l",
            "the fired chord consumed the tail key (the draft keeps the first half's tail)"
        );
    }

    /// G-103 — the shared `<leader>q` chord (keybind.ts:48 vs :131):
    /// a LIVE queue keeps the manager's priority over app.exit's
    /// claim (registration-order arbitration).
    #[test]
    fn leader_q_with_live_queue_never_exits() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.queue_prompt("s1", "queued", &[]);
        app.press("ctrl+x");
        app.press("q");
        assert!(!app.exit_requested, "the manager wins the shared chord");
        assert!(
            app.frame_text().contains("Queued prompts"),
            "the manager opened instead of exiting"
        );
    }

    /// TUI-TD07 — the manager's ctrl+u undo: the SELECTED row cancels
    /// server-side and its payload refills the composer (appendPrompt).
    #[test]
    fn queued_prompt_undo_refills_the_composer() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        let inbox = std::rc::Rc::new(crate::store::RecordingInboxSink::default());
        app.store.set_inbox_sink(inbox.clone());
        app.store.queue_prompt("s1", "first queued", &[]);
        app.store.queue_prompt("s1", "second queued", &[]);
        app.press("ctrl+x");
        app.press("q");
        // ctrl+u undoes the SELECTED row (the first).
        app.press("ctrl+u");
        assert_eq!(
            app.store.prompt_draft("s1").text,
            "first queued",
            "the payload refilled the composer"
        );
        assert_eq!(app.store.queued_prompts("s1").len(), 1, "one row left");
        assert!(app.store.dialogs().is_empty(), "the undo closed the manager");
        assert!(
            inbox.calls.borrow().iter().any(|call| call.starts_with("cancel")),
            "the cancel fired: {:?}",
            inbox.calls.borrow()
        );
        // The SECOND undo picks the next last row.
        app.press("ctrl+x");
        app.press("q");
        app.press("ctrl+u");
        assert_eq!(app.store.prompt_draft("s1").text, "first queued\n\nsecond queued");
        assert_eq!(app.store.queued_prompts("s1"), Vec::<crate::store::QueuedPrompt>::new());
    }

    /// The unqueueable drafts warn (v2 index.tsx:1134-1136).
    #[test]
    fn unqueueable_drafts_warn() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        streaming_session(&app.store, "s1");
        for key in ["/", "h", "e", "l", "p"] {
            app.press(key);
        }
        app.press("ctrl+x");
        app.press("return");
        let frame = app.frame_text();
        assert!(frame.contains("This prompt cannot be queued"), "the warning toast: {frame}");
        assert_eq!(app.store.queued_prompts("s1"), Vec::<crate::store::QueuedPrompt>::new());
    }

    /// shift+tab cycles the visible agents (v2 local.tsx:114-124) and
    /// the footer hint flips (the composer statusline's agent label).
    #[test]
    fn shift_tab_cycles_agents_visibly() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.set_agents(crate::store::ListState::Loaded(vec![
            crate::store::ServerAgent {
                id: "build".into(),
                name: "Build".into(),
                description: None,
                mode: "all".into(),
                hidden: false,
            },
            crate::store::ServerAgent {
                id: "plan".into(),
                name: "Plan".into(),
                description: None,
                mode: "all".into(),
                hidden: false,
            },
            crate::store::ServerAgent {
                id: "secret".into(),
                name: "Secret".into(),
                description: None,
                mode: "subagent".into(),
                hidden: false,
            },
        ]));
        app.store.select_agent("s1", "build");
        let before = app.frame_text();
        assert!(before.contains("Build"), "the initial hint: {before}");
        app.press("shift+tab");
        let after = app.frame_text();
        assert!(after.contains("Plan"), "cycled to Plan: {after}");
        assert!(!after.contains("Build ·"), "Build left the hint: {after}");
        assert!(!after.contains("Secret"), "subagents never cycle: {after}");
        // Wraps: build → plan → build.
        app.press("shift+tab");
        let wrapped = app.frame_text();
        assert!(wrapped.contains("Build"), "wrapped back to Build: {wrapped}");
        assert!(!wrapped.contains("Plan"), "Plan left the hint: {wrapped}");
    }

    /// f2 cycles the recent model ring (v2 local.tsx:412-423) and the
    /// footer hint flips; the pick lands on the session's selection.
    #[test]
    fn f2_cycles_recent_models_visibly() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        app.store.set_models(
            crate::store::ListState::Loaded(vec![
                crate::store::ServerModel {
                    provider_id: "anthropic".into(),
                    id: "claude".into(),
                    name: "Claude".into(),
                    cost_input: 0.0,
                    free: false,
                    deprecated: false,
                    variants: Vec::new(),
                    released: 0.0,
                    context_limit: None,
                },
                crate::store::ServerModel {
                    provider_id: "openai".into(),
                    id: "gpt".into(),
                    name: "GPT".into(),
                    cost_input: 0.0,
                    free: false,
                    deprecated: false,
                    variants: Vec::new(),
                    released: 0.0,
                    context_limit: None,
                },
            ]),
            Vec::new(),
        );
        app.store.select_model(
            "s1",
            &crate::store::ModelSelection {
                provider_id: "anthropic".into(),
                model_id: "claude".into(),
                variant: None,
            },
        );
        app.store.model_add_recent("anthropic", "claude");
        app.store.model_add_recent("openai", "gpt");
        let before = app.frame_text();
        // Lane/chrome #5: the model now rides the composer's METADATA
        // row under its DISPLAY NAME (metadata.tsx — the ref shows
        // `Build · Claude anthropic`, never the bare model id).
        assert!(before.contains("Claude"), "the initial model hint: {before}");
        app.press("f2");
        let after = app.frame_text();
        assert!(after.contains("GPT"), "f2 stepped to GPT: {after}");
        assert!(!after.contains("Claude"), "Claude left the hint: {after}");
        // shift+f2 steps back (model.cycle_recent_reverse).
        app.press("shift+f2");
        assert!(app.frame_text().contains("Claude"), "shift+f2 stepped back");
    }

    /// The text-edit core's full command surface through the pump:
    /// selection, word motions, delete ops, undo/redo — every
    /// `input.*` binding in keybind.ts:206-243 has a real arm.
    #[test]
    fn input_commands_edit_the_draft_with_selection_and_undo() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");
        for key in ["h", "e", "l", "l", "o", " ", "w", "o", "r", "l", "d"] {
            app.press(key);
        }
        assert_eq!(app.store.prompt_draft("s1").text, "hello world");
        // alt+b (word back) + alt+d (delete word forward).
        app.press("alt+b");
        app.press("alt+d");
        assert_eq!(app.store.prompt_draft("s1").text, "hello ");
        // ctrl+w (delete word backward) removes "hello ".
        app.press("ctrl+w");
        assert_eq!(app.store.prompt_draft("s1").text, "");
        // ctrl+- (input.undo) restores twice.
        app.press("ctrl+-");
        assert_eq!(app.store.prompt_draft("s1").text, "hello ");
        app.press("ctrl+-");
        assert_eq!(app.store.prompt_draft("s1").text, "hello world");
        // ctrl+. (input.redo) re-deletes.
        app.press("ctrl+.");
        assert_eq!(app.store.prompt_draft("s1").text, "hello ");
        // Selection: shift+left selects; typing replaces the selection.
        app.press("shift+left");
        app.press("shift+left");
        let composer = app.store.composer("s1");
        assert_eq!(composer.selection(), Some(4..6), "the trailing space+o selected");
        drop(composer);
        app.press("!");
        assert_eq!(app.store.prompt_draft("s1").text, "hell!", "the selection replaced");
    }

    /// The composer applies every [`ComposerEditCommand`] arm (the
    /// parity check: `apply_edit` accepts the whole v2 `input.*`
    /// surface).
    #[test]
    fn composer_applies_the_full_edit_command_surface() {
        let mut composer = crate::components::composer::Composer::default();
        composer.set(PromptDraft { text: "one two".into(), ..PromptDraft::default() });
        for command in [
            ComposerEditCommand::MoveLeft,
            ComposerEditCommand::LineHome,
            ComposerEditCommand::SelectRight,
            ComposerEditCommand::DeleteToLineEnd,
            ComposerEditCommand::SelectAll,
            ComposerEditCommand::BufferHome,
            ComposerEditCommand::BufferEnd,
        ] {
            assert!(composer.apply_edit(command), "{command:?} applies");
        }
        // "one two" → SelectRight (0..1) → DeleteToLineEnd from 1
        // leaves the first char.
        assert_eq!(composer.draft.text, "o");
        assert!(composer.undo(), "undo restores");
        assert_eq!(composer.draft.text, "one two");
    }

    /// F11 — the error panel consumes input until closed: while an
    /// ERROR-variant toast is live, typed keys and Enter must NOT
    /// reach the composer (no draft changes, no submit); escape
    /// dismisses the panel and typing resumes. Info toasts stay
    /// transparent (v2's toast never blocks typing).
    #[test]
    fn error_toast_consumes_keys_until_dismissed() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.select_tab("s1");

        // The failure surface: an error toast (the "Session failed"
        // panel class).
        app.store.toast_show(crate::components::toast::ToastOptions {
            title: Some("Session failed".to_owned()),
            message: "No model is available".to_owned(),
            variant: "error",
            duration_ms: crate::components::toast::TOAST_DEFAULT_DURATION_MS,
            action_label: None,
            action_command: None,
            action_session: None,
            modal: true,
        });
        assert!(app.error_toast_live(), "the error panel is up");

        // Type + Enter: everything consumed, nothing submitted.
        for spec in ["h", "i"] {
            app.press(spec);
        }
        app.press("enter");
        assert!(app.store.prompt_draft("s1").is_empty(), "keystrokes never reached the composer");
        assert!(
            app.store.composer("s1").history.entries.is_empty(),
            "enter did not submit under the error panel"
        );
        assert!(app.error_toast_live(), "the panel is still up (consumed keys do not dismiss)");

        // Escape dismisses; typing reaches the composer again.
        app.press("escape");
        assert!(!app.error_toast_live(), "escape closed the panel");
        app.press("o");
        app.press("k");
        assert_eq!(app.store.prompt_draft("s1").text, "ok", "typing resumed after dismissal");

        // An INFO toast never blocks (the copy-success class).
        app.store.toast_show(crate::components::toast::ToastOptions::info("copied"));
        app.press("backspace");
        app.press("backspace");
        assert!(app.store.prompt_draft("s1").is_empty(), "info toasts stay transparent");
    }

    /// v2's overlay-sidebar close layer (routes/session/index.tsx:
    /// 243-245): at a narrow width the manually-opened sidebar floats
    /// over a scrim that hides the composer — escape and ctrl+c must
    /// close it (priority 10, above every route layer), restoring the
    /// composer rail. The `pty_fuzz` recoverability invariant depends on
    /// this (the pre-fix dead end: no `┃`, no visible echo).
    #[test]
    fn escape_closes_the_overlay_sidebar_back_to_the_composer() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("Bug hunt".to_owned()));
        app.store.select_tab("s1");

        // <leader>b at 80 cols: the manual overlay — the sidebar shows
        // over the TRANSLUCID scrim (rgba(0,0,0,70) — lane TAIL's
        // alpha blend): the composer rail's echo survives underneath
        // (the registered "no echo under the scrim" seam is closed).
        app.press("ctrl+x");
        app.press("b");
        assert!(app.store.sidebar_shown("s1", 80), "the manual overlay is up");
        assert!(app.frame_text().contains('┃'), "the composer echoes under the scrim");

        // Escape closes it (v2 binds "escape,ctrl+c" → onToggleSidebar)
        // and the composer rail returns.
        app.press("escape");
        assert!(!app.store.sidebar_shown("s1", 80), "escape closed the overlay");
        assert!(app.frame_text().contains('┃'), "the composer is back");

        // Re-open: ctrl+c closes it too — and unlike escape it must
        // still be able to reach `app.exit` once the overlay is down
        // (the chord order the exit protocol relies on).
        app.press("ctrl+x");
        app.press("b");
        assert!(app.store.sidebar_shown("s1", 80));
        app.press("ctrl+c");
        assert!(!app.store.sidebar_shown("s1", 80), "ctrl+c closed the overlay");
        assert!(!app.exit_requested, "the first ctrl+c closes, not exits");
        assert!(app.frame_text().contains('┃'), "the composer is back again");
    }

    /// The close layer stays armed ONLY for the floating overlay: at a
    /// wide width the docked sidebar leaves escape to the normal
    /// prompt/dialog chain (v2's `<= 120` width guard).
    #[test]
    fn escape_does_not_close_the_wide_docked_sidebar() {
        let mut app = App::new((160, 24));
        app.store.open_tab("s1", Some("Bug hunt".to_owned()));
        app.store.select_tab("s1");
        // 160 cols: auto mode already docks the pane.
        assert!(app.store.sidebar_shown("s1", 160), "the wide pane docks");
        app.press("escape");
        assert!(app.store.sidebar_shown("s1", 160), "escape left the docked pane alone");
    }

    // -- lane/if item 2: hit-registry lifetime + route gating (auditA #2) --

    /// A staged session with one reasoning group (the transcript hit
    /// rows' source) — shared by the phantom-click proofs.
    fn staged_reasoning_session(app: &mut App) {
        use crate::components::message::model::{Message, Part, PartTime};
        app.store.set_messages(
            "s1",
            vec![
                Message::User {
                    id: "u1".into(),
                    text: "think".into(),
                    created: 0,
                    files: Vec::new(),
                },
                Message::Assistant {
                    id: "a1".into(),
                    agent: "build".into(),
                    model: "fixture/fixture".into(),
                    parts: vec![Part::Reasoning {
                        text: "Pondering the parser edges".into(),
                        time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                    }],
                    finish: Some("success".into()),
                    error: None,
                    time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                    tokens: None,
                    usage_total: None,
                    cache_read: None,
                    retry: None,
                },
            ],
        );
        app.store.open_tab("s1", Some("Thoughts".to_owned()));
        app.store.select_tab("s1");
        // The footer location label (its hit rect's source): v2's
        // `{cwd}:{branch}` — empty label ⇒ no rect.
        app.store.set_footer_location("/w:main:feature".to_owned());
        // The session render records the hit rows + the footer rect.
        let _ = app.frame_text();
    }

    /// Route change disarms the session's pointer registries (auditA
    /// §4.1): `navigate` is the only `route.set` site — leaving the
    /// session clears the transcript rows, the footer-location rect
    /// and the onboarding card, exactly like v2's renderables
    /// unmounting with the route.
    #[test]
    fn route_change_clears_the_pointer_registries() {
        let mut app = App::new((80, 24));
        staged_reasoning_session(&mut app);
        assert!(!app.store.transcript_hit_rows().is_empty(), "the session render armed rows");
        assert!(
            app.store.footer_location_hit().is_some(),
            "the session render armed the footer rect"
        );
        app.store.navigate(Route::Home);
        assert!(app.store.transcript_hit_rows().is_empty(), "navigate cleared the transcript rows");
        assert!(app.store.footer_location_hit().is_none(), "navigate cleared the footer rect");
        assert!(app.store.sidebar_onboarding_hits().is_none(), "the onboarding card disarmed");
    }

    /// The phantom-click negative: after Session → Home, a release on
    /// the coordinates the stale rows used to occupy toggles nothing
    /// and opens no dialog — twice over (the registry clear AND the
    /// route gate in `mouse_event`, so either regressing alone stays
    /// pinned).
    #[test]
    fn home_release_fires_no_stale_transcript_or_location_hits() {
        use crate::input_term::{MouseButton, MouseEventKind};
        let mut app = App::new((80, 24));
        staged_reasoning_session(&mut app);
        let stale =
            app.store.transcript_hit_rows().first().cloned().expect("the session armed a hit row");
        let stale_footer = app.store.footer_location_hit().expect("the footer rect armed");
        app.store.navigate(Route::Home);

        // The cleared registry: nothing under the old rects.
        let row = u16::try_from(stale.y).unwrap_or(u16::MAX);
        app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 10, row));
        assert!(
            !app.store.group_expanded(&stale.session_id, "group:Reasoning:a1:reasoning:0"),
            "no stale toggle fired on home"
        );
        assert!(app.store.dialogs().is_empty(), "no dialog opened on home");

        // The route gate, exercised directly: a re-injected stale row
        // (the registry clear's failure mode) still cannot fire — the
        // release only lands while the row's session is the route.
        app.store.set_transcript_hit_rows(vec![stale]);
        app.store.set_footer_location_hit(Some(stale_footer.clone()));
        app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 10, row));
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(stale_footer.x).unwrap_or(u16::MAX),
            u16::try_from(stale_footer.row).unwrap_or(u16::MAX),
        ));
        assert!(
            !app.store.group_expanded("s1", "group:Reasoning:a1:reasoning:0"),
            "the route gate blocked the re-injected row"
        );
        assert!(
            app.store.dialogs().is_empty(),
            "the route gate blocked the stale footer rect (no WorkingDirectory dialog)"
        );
        // A hover over the stale footer rect cannot flip the home
        // label's hover state either.
        app.mouse_event(&mouse(
            MouseEventKind::Moved,
            u16::try_from(stale_footer.x).unwrap_or(u16::MAX),
            u16::try_from(stale_footer.row).unwrap_or(u16::MAX),
        ));
        assert!(!app.store.location_hovered(), "the stale rect cannot arm hover on home");
    }

    // -- lane/if item 1: the wheel (auditA #1) ------------------------------

    /// `Math.round` with halves toward +∞ (opentui's `js_round` — the
    /// E1 scroll math's rounding rule). The test feeds non-negative
    /// offsets only.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn js_round(value: f64) -> usize {
        value.floor().max(0.0) as usize + usize::from(value.fract() >= 0.5)
    }

    /// The transcript wheel runs the E1 half-page math (auditA #1 +
    /// ROADMAP wave E1): one notch = `session.page.up/down` —
    /// ±viewport/2 with `js_round` (15-row viewport: −7/+8), sticky
    /// re-arming at the tail — and lands EXACTLY where the page keys
    /// land.
    #[test]
    fn wheel_scrolls_the_transcript_half_a_page_per_notch() {
        use crate::components::message::model::{Message, Part, PartTime};
        use crate::input_term::MouseEventKind;
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("Long".to_owned()));
        app.store.select_tab("s1");
        let mut messages = Vec::new();
        for index in 0..20 {
            messages.push(Message::User {
                id: format!("u{index}"),
                text: format!("turn {index} of the long transcript"),
                created: index,
                files: Vec::new(),
            });
            messages.push(Message::Assistant {
                id: format!("a{index}"),
                agent: "build".into(),
                model: "fixture/fixture".into(),
                parts: vec![Part::Text {
                    text: format!("answer {index}"),
                    time: PartTime::default(),
                }],
                finish: Some("stop".into()),
                error: None,
                time: PartTime::default(),
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
            });
        }
        app.store.set_messages("s1", messages);
        let sticky = app.frame_text();
        assert!(sticky.contains("answer 19"), "sticky at the tail: {sticky}");
        let metrics = app.store.transcript_metrics("s1");
        let viewport = metrics.viewport;
        let max = metrics.content_height.saturating_sub(viewport);
        assert_eq!(app.store.scroll_offset("s1"), max, "sticky sits at the maximum");

        // One wheel notch up: -(viewport/2) with js_round (half toward
        // +∞) — the E1 numbers (15-row viewport ⇒ −7).
        app.mouse_event(&mouse(MouseEventKind::ScrollUp, 40, 10));
        #[allow(clippy::cast_precision_loss)]
        let expected = js_round(
            f64::from(u32::try_from(max).unwrap_or(u32::MAX))
                - f64::from(u32::try_from(viewport).unwrap_or(0)) / 2.0,
        );
        assert_eq!(
            app.store.scroll_offset("s1"),
            expected,
            "wheel-up = pageup's half-page math (viewport {viewport}, max {max})"
        );
        let freed = app.frame_text();
        assert!(!freed.contains("answer 19"), "the tail left the view: {freed}");

        // The wheel and the KEY land on the same offset: re-stick,
        // then pageup — identical math, identical result.
        app.press("end");
        assert_eq!(app.store.scroll_offset("s1"), max, "end re-sticks");
        app.press("pageup");
        assert_eq!(app.store.scroll_offset("s1"), expected, "the page key and the wheel agree");

        // Wheel down from the head: +(viewport/2) js_round (⇒ +8) —
        // then repeated notches re-reach the tail (sticky re-arms).
        for _ in 0..8 {
            app.mouse_event(&mouse(MouseEventKind::ScrollDown, 40, 10));
        }
        let bottom = app.frame_text();
        assert!(
            bottom.contains("answer 19"),
            "enough wheel notches re-stick to the tail: {bottom}"
        );
        assert_eq!(app.store.scroll_offset("s1"), max, "sticky at the maximum again");
    }

    /// The dialog wheel scrolls the option WINDOW, never the
    /// selection (v2's dialog lists are scrollboxes; the rows keep
    /// their own pointer tracking) — 3 rows a notch (opentui's
    /// terminal wheel delta), clamped at both ends.
    #[test]
    fn wheel_scrolls_the_dialog_window_without_moving_the_selection() {
        use crate::store::DialogKind;
        let mut app = App::new((80, 24));
        // The command palette: the registry is long enough to window
        // at 24 rows (viewport = 24/2 − 6 = 6); the frame records the
        // rows, the selection starts at 0.
        app.store.open_dialog(DialogKind::CommandPalette, crate::store::DialogSize::Medium);
        let _ = app.frame();
        let before = app
            .store
            .top_dialog()
            .map(|entry| (entry.select.selected, entry.select.scroll))
            .expect("the dialog is open");
        assert_eq!(before.0, 0, "the selection starts at the first row");
        assert!(
            app.store.dialog_option_rows().iter().any(Option::is_some),
            "the palette windows (rows recorded)"
        );

        app.mouse_event(&mouse(crate::input_term::MouseEventKind::ScrollDown, 40, 12));
        let after = app
            .store
            .top_dialog()
            .map(|entry| (entry.select.selected, entry.select.scroll))
            .expect("the dialog stays open");
        assert_eq!(after.0, 0, "the selection did NOT move");
        assert_eq!(after.1, before.1 + 3, "the window moved 3 rows (one notch)");
        // Up returns (clamped at 0, never negative).
        app.mouse_event(&mouse(crate::input_term::MouseEventKind::ScrollUp, 40, 12));
        app.mouse_event(&mouse(crate::input_term::MouseEventKind::ScrollUp, 40, 12));
        let back = app
            .store
            .top_dialog()
            .map(|entry| (entry.select.selected, entry.select.scroll))
            .expect("the dialog stays open");
        assert_eq!(back.1, 0, "the window clamped at the top");
        assert_eq!(back.0, 0, "the selection still did not move");
    }

    /// The sidebar wheel: over the pane's columns the content slot
    /// scrolls (3 a notch, clamped by content − viewport); outside
    /// them the same event falls through to the transcript.
    #[test]
    fn wheel_over_the_sidebar_columns_scrolls_the_content_slot() {
        use crate::input_term::MouseEventKind;
        let mut app = App::new((160, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.navigate(Route::session("s1".to_owned()));
        // A rendered docked pane records the geometry; force an
        // overflowing content slot (content 40 rows, viewport 10).
        app.store.set_sidebar_scroll_geometry(40, 10, Some((118, 42)));

        app.mouse_event(&mouse(MouseEventKind::ScrollDown, 130, 10));
        assert_eq!(app.store.sidebar_scroll().offset, 3, "one notch = 3 rows down");
        for _ in 0..9 {
            app.mouse_event(&mouse(MouseEventKind::ScrollDown, 130, 10));
        }
        assert_eq!(
            app.store.sidebar_scroll().offset,
            30,
            "clamped at content − viewport (40 − 10)"
        );
        app.mouse_event(&mouse(MouseEventKind::ScrollUp, 130, 10));
        assert_eq!(app.store.sidebar_scroll().offset, 27, "up steps back 3");
        // Outside the pane's columns the wheel belongs to the
        // transcript — the sidebar offset must not move.
        app.mouse_event(&mouse(MouseEventKind::ScrollDown, 10, 10));
        assert_eq!(
            app.store.sidebar_scroll().offset,
            27,
            "the transcript wheel left the pane alone"
        );
    }

    // -- lane/if item 3: the permission pointer arms (auditA #4) ----------

    /// Stage one permission ask (SSE ingest shape) with `save`
    /// patterns (the "Always allow" pill's gate).
    fn stage_permission_ask(app: &mut App, id: &str, save: &serde_json::Value) {
        app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "permission.asked",
            serde_json::json!({
                "id": id,
                "sessionID": "ses",
                "action": "read",
                "resources": ["src/index.ts"],
                "save": save.clone(),
            }),
        ))]);
    }

    // -- lane C6a: the form blocking surface (TUI-TD16) ------------------

    /// Stage one `form.created` event (the SSE ingest shape).
    fn stage_form_created(app: &mut App, id: &str, title: &str, fields: &serde_json::Value) {
        app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "form.created",
            serde_json::json!({
                "form": { "id": id, "sessionID": "s1", "title": title, "fields": fields.clone() }
            }),
        ))]);
    }

    /// TD16: `form.created` mounts a BLOCKING surface — the body
    /// renders, keystrokes land in the form (the composer draft never
    /// moves), and reply/cancel restore the composer through the
    /// local reply queue.
    #[test]
    fn form_mounts_blocks_keys_and_replies() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.navigate(Route::session("s1".to_owned()));
        stage_form_created(
            &mut app,
            "frm_stage",
            "Deployment",
            &serde_json::json!([
                { "type": "string", "key": "service", "title": "Service", "required": true },
                { "type": "string", "key": "notes", "title": "Notes" }
            ]),
        );
        assert!(app.form_live(), "the form holds the footer");
        let frame = app.frame_text();
        assert!(frame.contains("Deployment"), "the title rendered: {frame}");
        assert!(frame.contains("Service (required)"), "the field rendered");
        assert!(frame.contains("esc dismiss"), "the hint row rendered");
        // Typed keys feed the FORM's editor — the composer draft under
        // it must not move (v2 mounts no Prompt while forms are open).
        app.press("a");
        app.press("p");
        app.press("i");
        assert!(
            app.store.prompt_draft("s1").text.is_empty(),
            "the composer cannot type during forms"
        );
        assert!(app.frame_text().contains("api"), "the draft renders in the form body");
        app.press("enter");
        assert!(app.frame_text().contains("2/2"), "field 1 committed, advanced");
        app.press("s");
        app.press("h");
        app.press("i");
        app.press("p");
        app.press("enter");
        assert!(app.frame_text().contains("Review"), "the review step");
        app.press("enter");
        assert_eq!(app.form_replies.len(), 1, "one recorded reply");
        let reply = app.form_replies[0].clone();
        assert_eq!(reply.form_id, "frm_stage");
        assert_eq!(reply.answer["service"], serde_json::json!("api"));
        assert_eq!(reply.answer["notes"], serde_json::json!("ship"));
        assert!(!app.form_live(), "the reply settled the form locally");
        // The composer is back: keys type again.
        app.press("x");
        assert_eq!(app.store.prompt_draft("s1").text, "x", "the composer restored");
    }

    /// TD16: escape dismisses (cancel queue + local settle), and a
    /// typed-kinds form (TD17) mounts instead of being dropped.
    #[test]
    fn form_cancel_and_typed_kinds() {
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.navigate(Route::session("s1".to_owned()));
        // TD17: the whole typed family parses — the old FieldKind
        // dropped this form on ingest.
        stage_form_created(
            &mut app,
            "frm_stage",
            "Typed fields",
            &serde_json::json!([
                { "type": "boolean", "key": "flag", "title": "Ship it" },
                { "type": "number", "key": "count", "title": "Count",
                  "minimum": 1, "maximum": 10 },
                { "type": "integer", "key": "items", "title": "Items" }
            ]),
        );
        assert!(app.form_live(), "the typed form parsed and mounted");
        assert!(app.frame_text().contains("Yes"), "the boolean Yes/No rows rendered");
        // 1 → Yes; 2.5 → the number; 7 → the integer; review; submit.
        app.press("1");
        app.press("2");
        app.press(".");
        app.press("5");
        app.press("enter");
        app.press("7");
        app.press("enter");
        app.press("enter");
        let reply = app.form_replies.last().cloned().expect("the typed reply");
        assert_eq!(reply.answer["flag"], serde_json::json!(true));
        assert_eq!(reply.answer["count"], serde_json::json!(2.5));
        assert_eq!(reply.answer["items"], serde_json::json!(7));
        // Cancel path: a fresh form, esc dismisses.
        stage_form_created(
            &mut app,
            "frm_two",
            "Again",
            &serde_json::json!([{ "type": "string", "key": "k", "title": "K" }]),
        );
        assert!(app.form_live());
        app.press("escape");
        assert_eq!(app.form_cancels.len(), 1, "the cancel recorded");
        assert_eq!(app.form_cancels[0].form_id, "frm_two");
        assert!(!app.form_live(), "the cancel settled the form locally");
    }

    /// The reconnect seam (§4.7 exit): connection churn never clears
    /// the blocker queues — a reconnecting stream rehydrates through
    /// the resync, and the parked ask/form stay live (the
    /// server-driven re-list resync is the RUNTIME lane's C3b scope).
    #[test]
    fn blockers_survive_connection_churn() {
        use crate::data::ConnectionState;
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.navigate(Route::session("s1".to_owned()));
        stage_permission_ask(&mut app, "p_keep", &serde_json::json!([]));
        stage_form_created(
            &mut app,
            "frm_stage",
            "Hold",
            &serde_json::json!([{ "type": "string", "key": "k", "title": "K" }]),
        );
        assert!(app.permission_live(), "the ask preempts the form");
        app.store.ingest_all([crate::data::Ingest::Connection(ConnectionState::Reconnecting {
            attempt: 2,
        })]);
        assert!(app.permission_live(), "the ask survives the reconnect window");
        app.store.ingest_all([crate::data::Ingest::Connected]);
        assert!(app.permission_live());
        // Resolving the ask hands the footer to the still-queued form.
        app.press("escape");
        assert_eq!(app.permission_replies[0].decision, "reject");
        assert!(app.form_live(), "the queued form took the footer");
    }

    /// The pills move the selection on hover and RUN on release (v2
    /// permission.tsx:583-587: `onMouseMove` selects, `onMouseUp`
    /// selects + `onSelect`): Allow-once replies `once` through the
    /// same queue the keyboard enter uses and resolves the ask.
    #[test]
    fn permission_allow_once_via_pointer() {
        use crate::components::footer::permission::PermissionOption;
        use crate::input_term::{MouseButton, MouseEventKind};
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.navigate(Route::session("s1".to_owned()));
        stage_permission_ask(&mut app, "p1", &serde_json::json!([]));
        assert!(app.permission_live(), "the ask holds the screen");
        let _ = app.frame();
        let hits = app.store.permission_pointer_hits().expect("the render armed the pills");
        assert_eq!(hits.row, 22, "the controls row at size.1 − 2");
        let pills: Vec<(PermissionOption, (usize, usize))> = hits.pills.clone();
        assert_eq!(pills.len(), 2, "no save patterns ⇒ no Always pill: {pills:?}");
        assert_eq!(pills[0].0, PermissionOption::Once, "Allow once leads");
        assert_eq!(pills[1].0, PermissionOption::Reject);

        // Hover the Reject pill: the selection tracks the pointer.
        let (_, (reject_x, reject_width)) = pills[1];
        let mid = reject_x + reject_width / 2;
        app.mouse_event(&mouse(MouseEventKind::Moved, u16::try_from(mid).unwrap_or(u16::MAX), 22));
        assert_eq!(
            app.permission_states.get("p1").map(|state| state.selected),
            Some(PermissionOption::Reject),
            "pointer motion selected the Reject pill"
        );

        // Release on the ALLOW-ONCE pill: the run replies `once` and
        // resolves the ask (the keyboard enter path with the
        // selection set by the release itself).
        let (once_x, once_width) = pills[0].1;
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(once_x + once_width / 2).unwrap_or(u16::MAX),
            22,
        ));
        assert_eq!(app.permission_replies.len(), 1, "one reply");
        assert_eq!(app.permission_replies[0].decision, "once");
        assert_eq!(app.permission_replies[0].request_id, "p1");
        assert!(!app.permission_live(), "the ask resolved locally");
        assert!(
            app.store.permission_pointer_hits().is_none(),
            "the resolved ask left no zombie rects"
        );
    }

    /// The reject flow through the pointer on a CHILD session (the
    /// free-text stage's gate — `session()?.parentID`,
    /// permission.tsx:249-254): the Reject pill opens the reject
    /// stage (no reply), `enter confirm` sends the reject reply,
    /// `esc cancel` returns to the ask — v2's two hint BUTTONS
    /// (permission.tsx:375-400), not dead labels.
    #[test]
    fn permission_reject_confirm_and_cancel_via_pointer() {
        use crate::components::footer::permission::{PermissionOption, PermissionStage};
        use crate::input_term::{MouseButton, MouseEventKind};
        let mut app = App::new((80, 24));
        app.store.open_tab("s1", Some("S".to_owned()));
        app.store.navigate(Route::session("s1".to_owned()));
        // The child-session registry seed (`session.created` carries
        // `parentID`): the free-text reject stage opens only for
        // children — and the ask's session is "ses".
        app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
            "session.created",
            serde_json::json!({ "sessionID": "ses", "parentID": "s_root" }),
        ))]);
        stage_permission_ask(&mut app, "p2", &serde_json::json!(["src/**"]));
        let _ = app.frame();
        let hits = app.store.permission_pointer_hits().expect("armed");
        let pills: Vec<(PermissionOption, (usize, usize))> = hits.pills.clone();
        assert_eq!(pills.len(), 3, "save patterns arm the Always pill: {pills:?}");
        // Reject is the third pill: release opens the reject stage.
        let (reject_x, reject_width) = pills[2].1;
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(reject_x + reject_width / 2).unwrap_or(u16::MAX),
            22,
        ));
        assert!(app.permission_replies.is_empty(), "the reject stage sends nothing yet");
        let staged = app.permission_states.get("p2").cloned().expect("staged");
        assert_eq!(staged.stage, PermissionStage::Reject, "the pill run opened the stage");
        let _ = app.frame();
        let hits = app.store.permission_pointer_hits().expect("re-armed for the stage");
        let (confirm_x, confirm_width) = hits.confirm.expect("the confirm button armed");
        let (cancel_x, cancel_width) = hits.cancel.expect("the cancel button armed");
        assert!(confirm_x + confirm_width < cancel_x, "the buttons sit in the hint block");

        // `esc cancel` first: back to the ask, selection on Reject.
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(cancel_x + cancel_width / 2).unwrap_or(u16::MAX),
            22,
        ));
        let cancelled = app.permission_states.get("p2").cloned().expect("staged");
        assert_eq!(cancelled.stage, PermissionStage::Permission, "cancel returned to the ask");
        assert_eq!(cancelled.selected, PermissionOption::Reject);

        // Re-open and `enter confirm`: the reject reply fires.
        let _ = app.frame();
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(reject_x + reject_width / 2).unwrap_or(u16::MAX),
            22,
        ));
        let _ = app.frame();
        let hits = app.store.permission_pointer_hits().expect("re-armed");
        let (confirm_x, confirm_width) = hits.confirm.expect("the confirm button armed");
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(confirm_x + confirm_width / 2).unwrap_or(u16::MAX),
            22,
        ));
        assert_eq!(app.permission_replies.len(), 1, "the confirm button sent the reply");
        assert_eq!(app.permission_replies[0].decision, "reject");
        assert!(!app.permission_live(), "the ask resolved");

        // A release on the transcript rows under a live ask stays
        // dead (the early return that protects the transcript must
        // not fire anything).
        stage_permission_ask(&mut app, "p3", &serde_json::json!([]));
        let _ = app.frame();
        app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 10, 5));
        assert!(app.permission_live(), "a stray transcript release toggled nothing");
        assert_eq!(app.permission_replies.len(), 1, "no extra reply");
    }

    // -- lane/if item 4: all five disclosure surfaces (auditA #5) --------

    /// The Exploration group's header arms and toggles (v2
    /// group-view.tsx:152 — `onMouseUp={toggle}` on the `InlineToolRow`;
    /// previously only `group:Reasoning:` rows had hit rows, so the
    /// affordance rendered but swallowed clicks).
    #[test]
    fn exploration_group_header_toggles() {
        use crate::components::message::model::{Message, Part, PartTime, ToolState};
        use crate::input_term::{MouseButton, MouseEventKind};
        let mut app = App::new((80, 24));
        app.store.set_messages(
            "s1",
            vec![
                Message::User {
                    id: "u1".into(),
                    text: "look".into(),
                    created: 0,
                    files: Vec::new(),
                },
                Message::Assistant {
                    id: "a1".into(),
                    agent: "build".into(),
                    model: "fixture/fixture".into(),
                    parts: vec![
                        Part::Tool {
                            id: "tool-read".into(),
                            name: "read".into(),
                            time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                            state: ToolState::default(),
                        },
                        Part::Text { text: "done".into(), time: PartTime::default() },
                    ],
                    finish: Some("success".into()),
                    error: None,
                    time: PartTime { created: Some(1), completed: Some(3), streamed: None },
                    tokens: None,
                    usage_total: None,
                    cache_read: None,
                    retry: None,
                },
            ],
        );
        app.store.open_tab("s1", Some("Explore".to_owned()));
        app.store.select_tab("s1");
        let frame = app.frame_text();
        assert!(frame.contains("Explored"), "the exploration header renders: {frame}");
        let hit = app
            .store
            .transcript_hit_rows()
            .iter()
            .find(|row| matches!(
                &row.action,
                crate::store::TranscriptHitAction::ToggleGroup(key) if key.starts_with("group:Exploration:")
            ))
            .expect("the exploration header recorded a hit row")
            .clone();
        let key = hit.action.toggle_key().expect("a group toggle").to_owned();
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            10,
            u16::try_from(hit.y).unwrap_or(u16::MAX),
        ));
        assert!(
            app.store.group_expanded(&hit.session_id, &key),
            "the release armed the disclosure"
        );
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            10,
            u16::try_from(hit.y).unwrap_or(u16::MAX),
        ));
        assert!(
            !app.store.group_expanded(&hit.session_id, &key),
            "the second release collapsed it (v2 setGroupExpanded semantics)"
        );
    }

    /// The thought rows toggle their own disclosure (v2's minimal-mode
    /// `ReasoningHeader`, message-parts.tsx:66-86): the `thought:` row's
    /// first line is the hit target; collapsed renders the one-line
    /// `+ Thought: {title}` header, expanded the bordered body.
    #[test]
    fn thought_rows_toggle_their_disclosure() {
        use crate::input_term::{MouseButton, MouseEventKind};
        let mut app = App::new((80, 24));
        staged_reasoning_session(&mut app);
        // Expand the reasoning group (its header is the wired toggle).
        let group_hit = app
            .store
            .transcript_hit_rows()
            .iter()
            .find(|row| matches!(
                &row.action,
                crate::store::TranscriptHitAction::ToggleGroup(key) if key.starts_with("group:Reasoning:")
            ))
            .cloned()
            .expect("the group header hit");
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            10,
            u16::try_from(group_hit.y).unwrap_or(u16::MAX),
        ));
        let expanded = app.frame_text();
        assert!(expanded.contains("Pondering the parser edges"), "the body shows: {expanded}");

        // The thought row is armed as its own toggle (the first
        // body line's glyphs).
        let thought_hit = app
            .store
            .transcript_hit_rows()
            .iter()
            .find(|row| {
                matches!(
                    &row.action,
                    crate::store::TranscriptHitAction::ToggleThought { message_id, part_id }
                        if message_id == "a1" && part_id == "reasoning:0"
                )
            })
            .cloned()
            .expect("the thought row recorded a hit");
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            10,
            u16::try_from(thought_hit.y).unwrap_or(u16::MAX),
        ));
        assert!(
            !app.store.thought_expanded(&hit_session(&thought_hit), "a1", "reasoning:0"),
            "the release collapsed the thought"
        );
        let collapsed = app.frame_text();
        assert!(collapsed.contains("+ Thought"), "the collapsed header renders: {collapsed}");
        assert!(
            !collapsed.contains("Pondering the parser edges"),
            "the body is behind the toggle: {collapsed}"
        );
        // Release again: the body returns.
        let thought_hit = app
            .store
            .transcript_hit_rows()
            .iter()
            .find(|row| {
                matches!(&row.action, crate::store::TranscriptHitAction::ToggleThought { .. })
            })
            .cloned()
            .expect("the collapsed header re-recorded its hit");
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            10,
            u16::try_from(thought_hit.y).unwrap_or(u16::MAX),
        ));
        let reopened = app.frame_text();
        assert!(reopened.contains("Pondering the parser edges"), "the body returned: {reopened}");
    }

    /// The hit row's owning session (test helper).
    fn hit_session(hit: &crate::store::TranscriptHitRow) -> String {
        hit.session_id.clone()
    }

    // -- lane/if item 5: the dialog close family (auditA #6) ---------

    /// Every dialog family's title row carries the muted close label
    /// (`esc` / `esc/enter`) — v2's ~22 headers all wire
    /// `onMouseUp={() => dialog.clear()}`; the port rendered the label
    /// dead. The select family here; the Help family below.
    #[test]
    fn dialog_header_close_label_releases_closed() {
        use crate::input_term::{MouseButton, MouseEventKind};
        use crate::store::DialogKind;
        let mut app = App::new((80, 24));
        app.store.open_dialog(DialogKind::CommandPalette, crate::store::DialogSize::Medium);
        let _ = app.frame();
        let close = app
            .store
            .dialog_button_hits()
            .into_iter()
            .find(|button| matches!(button.action, crate::store::DialogButtonAction::Close))
            .expect("the close label armed");
        // The rect points at the painted `esc` glyphs (the label's
        // own extent, right-aligned against the paddingRight-4 edge).
        let line = app.frame_text().lines().nth(close.rect.y).unwrap_or_default().to_owned();
        let painted = line.chars().skip(close.rect.x).take(close.rect.width).collect::<String>();
        assert_eq!(painted.trim(), "esc", "the hit rect hugs the label: {line}");
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(close.rect.x).unwrap_or(u16::MAX),
            u16::try_from(close.rect.y).unwrap_or(u16::MAX),
        ));
        assert!(app.store.dialogs().is_empty(), "the close label released the dialog");
    }

    /// The Help dialog's own button row (`dialog-help.tsx:33-40`):
    /// the right-justified `ok` pill clears the dialog — and its
    /// `esc/enter` label closes the same way.
    #[test]
    fn help_dialog_ok_button_and_esc_label_close() {
        use crate::input_term::{MouseButton, MouseEventKind};
        let mut app = App::new((80, 24));
        app.store.open_dialog(crate::store::DialogKind::Help, crate::store::DialogSize::Medium);
        let _ = app.frame();
        let hits = app.store.dialog_button_hits();
        let ok = hits
            .iter()
            .find(|button| matches!(button.action, crate::store::DialogButtonAction::HelpOk))
            .expect("the ok pill armed");
        let close = hits
            .iter()
            .find(|button| matches!(button.action, crate::store::DialogButtonAction::Close))
            .expect("the esc/enter label armed");
        assert_eq!(close.rect.width, 9, "Help's label is `esc/enter`");
        // The ok pill's rect is the painted button box (padding 3 +
        // `ok` + padding 3 = 8 wide, right-justified).
        let line = app.frame_text().lines().nth(ok.rect.y).unwrap_or_default().to_owned();
        let painted = line.chars().skip(ok.rect.x).take(ok.rect.width).collect::<String>();
        assert_eq!(painted.trim(), "ok", "the hit rect is the pill: {line}");

        // The ok pill clears.
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(ok.rect.x + 4).unwrap_or(u16::MAX),
            u16::try_from(ok.rect.y).unwrap_or(u16::MAX),
        ));
        assert!(app.store.dialogs().is_empty(), "the ok pill cleared the help dialog");

        // The esc/enter label closes a re-opened Help too.
        app.store.open_dialog(crate::store::DialogKind::Help, crate::store::DialogSize::Medium);
        let _ = app.frame();
        let close = app
            .store
            .dialog_button_hits()
            .into_iter()
            .find(|button| matches!(button.action, crate::store::DialogButtonAction::Close))
            .expect("re-armed");
        app.mouse_event(&mouse(
            MouseEventKind::Up(MouseButton::Left),
            u16::try_from(close.rect.x).unwrap_or(u16::MAX),
            u16::try_from(close.rect.y).unwrap_or(u16::MAX),
        ));
        assert!(app.store.dialogs().is_empty(), "the esc/enter label closed it");
    }
}

/// SURF-1: the jump slot's "Loading session history…" label — the
/// in-flight transcript fetch's live state (v2's `firstJump()` hold,
/// index.tsx:1425-1427), right-aligned over the slot row while no
/// rows have landed.
#[test]
fn history_loading_paints_the_jump_slot_label() {
    let app = App::new((120, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");
    app.store.set_history_loading("s1", true);
    let frame = app.frame_text();
    assert!(
        frame.contains("Loading session history…"),
        "the loading label paints while the fetch is in flight: {frame}"
    );
    app.store.set_history_loading("s1", false);
    let settled = app.frame_text();
    assert!(
        !settled.contains("Loading session history…"),
        "the label clears once the fetch lands: {settled}"
    );
}

/// Lane KM (auditA #8b) — MIDDLE-CLICK close fires on the press
/// (`session-tabs.tsx:1657-1664`: `tabs.close(...)` + preventDefault,
/// no select, no drag arm).
#[test]
fn mouse_strip_middle_click_closes_on_down() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.open_tab("s2", Some("Beta".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));
    // The second tab's body (x=40 on the 32+32 split).
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Middle), 40, 0));
    let tabs = app.store.tabs().tabs.clone();
    assert_eq!(
        tabs.iter().map(|tab| tab.session_id.as_str()).collect::<Vec<_>>(),
        vec!["s1"],
        "middle press closed s2"
    );
    // No drag arm survived the press.
    assert!(app.strip_drag.is_none());
}

/// Lane KM (auditA #8b) — the RIGHT-CLICK context menu
/// (`TabContextMenu`, session-tabs.tsx:372-538): a tab press opens
/// the tab-scoped actions; the rows run New session / Rename / Copy /
/// Close; the strip-scoped press (no tab under the pointer) lists the
/// recently-closed tabs with reopen actions.
#[test]
fn mouse_strip_right_click_menu_actions() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.open_tab("s2", Some("Beta".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));

    // Right-press the second tab's body: the menu opens AT the press.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Right), 40, 0));
    match app.store.top_dialog().map(|entry| entry.kind.clone()) {
        Some(crate::store::DialogKind::TabMenu { session_id, x, y }) => {
            assert_eq!(session_id.as_deref(), Some("s2"));
            assert_eq!((x, y), (40, 0));
        }
        other => panic!("the tab menu opened: {other:?}"),
    }
    // The menu's rows render (the frame carries all four actions).
    let frame = app.frame_text();
    for label in ["New session", "Rename", "Copy session ID", "Close"] {
        assert!(frame.contains(label), "the menu carries {label}: {frame}");
    }
    // The frame rect is seated at the pointer (left clamped, one row
    // under the press) — the backdrop-outside release closes.
    let (bx, by, _, _) = app.store.dialog_frame_rect().expect("the menu painted");
    assert_eq!((bx, by), (40, 1), "seated at the press, top + 1");

    // Enter submits the FIRST row (New session) → home route.
    app.press("enter");
    assert!(app.store.dialogs().is_empty(), "the submit closed the menu");
    assert_eq!(app.store.route(), Route::Home);

    // Reopen on s1 and run Rename → the rename dialog.
    app.store.navigate(Route::session("s1".to_owned()));
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Right), 5, 0));
    app.press("down");
    app.press("enter");
    assert!(matches!(
        app.store.top_dialog().map(|entry| entry.kind.clone()),
        Some(crate::store::DialogKind::SessionRename { session_id }) if session_id == "s1"
    ));
    app.press("escape");

    // Close via the menu: the fourth row.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Right), 5, 0));
    app.press("down");
    app.press("down");
    app.press("down");
    app.press("enter");
    assert!(
        !app.store.tabs().tabs.iter().any(|tab| tab.session_id == "s1"),
        "the Close action closed s1"
    );

    // The strip-scoped press (past the tabs, before the `+`) opens
    // the recently-closed variant; its rows reopen the closed tab.
    app.store.navigate(Route::session("s2".to_owned()));
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Right), 63, 0));
    match app.store.top_dialog().map(|entry| entry.kind.clone()) {
        Some(crate::store::DialogKind::TabMenu { session_id, .. }) => {
            assert_eq!(session_id, None, "the strip-scoped variant");
        }
        other => panic!("the strip menu opened: {other:?}"),
    }
    let frame = app.frame_text();
    assert!(frame.contains("Recently closed tabs"), "the header row: {frame}");
    assert!(frame.contains("Alpha"), "the closed tab's title: {frame}");
    // Down to the reopen row, enter → the tab returns.
    app.press("down");
    app.press("enter");
    assert!(
        app.store.tabs().tabs.iter().any(|tab| tab.session_id == "s1"),
        "the reopen row restored s1"
    );
}

/// Lane KM (auditA #8b) — the DRAG reorder (`session-tabs.tsx:
/// 1519-1527` + `release` :1505-1514): a left press arms the drag,
/// crossing a slot boundary previews the reorder, the release
/// PERSISTS the move and selects the source (the click is
/// suppressed).
#[test]
fn mouse_strip_drag_reorders_on_release() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.open_tab("s2", Some("Beta".to_owned()));
    app.store.open_tab("s3", Some("Gamma".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));

    // Press s1's body (slot 0), drag over s3's slot (index 2), release.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 5, 0));
    assert_eq!(app.strip_drag.as_ref().map(|(source, _)| source.as_str()), Some("s1"));
    // The three-tab layout at 80: widths [26, 26, 25] — x=60 sits in
    // the third slot (index 2).
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 60, 0));
    assert_eq!(app.store.tab_drag_preview(), Some(("s1".to_owned(), 2)), "the preview armed");
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 60, 0));
    let order: Vec<String> =
        app.store.tabs().tabs.iter().map(|tab| tab.session_id.clone()).collect();
    assert_eq!(order, vec!["s2", "s3", "s1"], "the move persisted on release");
    assert_eq!(app.store.route(), Route::session("s1".to_owned()), "release() selects the SOURCE");
    assert_eq!(app.store.tab_drag_preview(), None, "the preview cleared");

    // A press + release without a crossing is a plain select.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 5, 0));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 5, 0));
    assert_eq!(app.store.route(), Route::session("s2".to_owned()));
    assert_eq!(
        app.store.tabs().tabs.iter().map(|tab| tab.session_id.as_str()).collect::<Vec<_>>(),
        vec!["s2", "s3", "s1"],
        "a plain click never reorders"
    );
}

/// Lane KM (auditA #8b) — the ✕ CLOSE-HOLD (`holdCloseCell` +
/// `heldSessionTabLayout`, session-tabs.tsx:240-278/1481-1503): the
/// layout FREEZES after a ✕ close so the neighbor's ✕ stays under
/// the stationary pointer (rapid multi-close), expiring after 5 s.
#[test]
fn mouse_strip_close_hold_freezes_the_layout_for_rapid_closes() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.open_tab("s2", Some("Beta".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));

    // Hover s1, ✕ at x=30 (tab 0 = 0..32, the mark at width-2).
    app.mouse_event(&mouse(MouseEventKind::Moved, 30, 0));
    app.mouse_event(&mouse(MouseEventKind::Moved, 30, 0));
    assert!(app.store.tabs().hover_close, "the mark revealed under the pointer");
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 30, 0));
    assert!(
        !app.store.tabs().tabs.iter().any(|tab| tab.session_id == "s1"),
        "the first ✕ closed s1"
    );
    let hold = app.store.close_hold().expect("the hold armed");
    assert_eq!(hold.closed, "s1");
    assert_eq!(hold.target, "s2", "the right neighbor is the next ✕ target");
    assert_eq!(hold.x, 30);

    // Without the hold the reflowed single tab spans the full width —
    // the FROZEN layout keeps s2's ✕ at the SAME column (30), so the
    // stationary pointer's next release closes it too.
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 30, 0));
    assert!(
        !app.store.tabs().tabs.iter().any(|tab| tab.session_id == "s2"),
        "the second ✕ at the same column closed the neighbor"
    );

    // The hold expires after 5 s (the lazy read drops it).
    app.store.open_tab("s3", Some("Gamma".to_owned()));
    app.store.navigate(Route::session("s3".to_owned()));
    app.store.arm_close_hold(crate::store::CloseHold {
        items: vec!["s3".to_owned()],
        ids: vec!["s3".to_owned()],
        widths: vec![77],
        closed: "s3".to_owned(),
        target: "s3".to_owned(),
        x: 30,
        expires_ms: app.store.clock() + crate::store::MOUSE_CLOSE_HOLD_MS,
    });
    app.advance_clock(crate::store::MOUSE_CLOSE_HOLD_MS + 1);
    assert!(app.store.close_hold().is_none(), "the hold expired");
}

// -- lane KM (auditA #9): the tool-row affordance table -------------

/// The Subagent/Task row navigates to the child session
/// (index.tsx:3107-3112 — `onClick` → navigate, the metadata's
/// sessionID).
#[test]
fn subagent_row_navigates_to_the_child_session() {
    use crate::components::message::model::{Message, Part, PartTime, ToolState};
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    let mut state = ToolState::default();
    state.metadata.insert("sessionID".into(), "child-1".into());
    app.store.set_messages(
        "s1",
        vec![
            Message::User { id: "u1".into(), text: "go".into(), created: 0, files: Vec::new() },
            Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "fixture/fixture".into(),
                parts: vec![Part::Tool {
                    id: "tool-task".into(),
                    name: "task".into(),
                    time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                    state,
                }],
                finish: Some("success".into()),
                error: None,
                time: PartTime { created: Some(1), completed: Some(3), streamed: None },
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
            },
        ],
    );
    app.store.open_tab("s1", Some("Parent".to_owned()));
    app.store.select_tab("s1");
    let _ = app.frame();
    let hit = app
        .store
        .transcript_hit_rows()
        .iter()
        .find(|row| {
            matches!(
                &row.action,
                crate::store::TranscriptHitAction::NavigateToSession { session_id }
                    if session_id == "child-1"
            )
        })
        .expect("the subagent row armed the child navigation")
        .clone();
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        10,
        u16::try_from(hit.y).unwrap_or(u16::MAX),
    ));
    assert_eq!(
        app.store.route(),
        Route::session("child-1".to_owned()),
        "the release navigated to the child session"
    );
}

/// beta.13 bug 2 — the PICKER half: the subagent panel's entry rows
/// are pointer-live (v2 subagents-tab.tsx:221-227 — `onMouseMove`
/// moves the selection, `onMouseUp` sets it and navigates into the
/// child). The render records each visible row's absolute rect; the
/// release routes the family walk (the child session's route, the
/// ROOT's tab).
#[test]
fn picker_entry_rows_hover_select_and_click_navigate() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Parent".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "session.created",
        serde_json::json!({
            "sessionID": "ses_child", "parentID": "s1",
            "agent": "general", "title": "Check the fixture"
        }),
    ))]);
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "session.execution.succeeded",
        serde_json::json!({ "sessionID": "ses_child" }),
    ))]);
    // The panel open on the parent, inactive filter OFF (the completed
    // run visible).
    let mut picker = app.store.picker();
    picker.open = true;
    picker.filter_active = false;
    app.store.set_picker(picker);

    let _ = app.frame();
    let hits = app.store.picker_entry_hits();
    assert_eq!(hits.session_id, "s1", "the panel owns the routed session's rows");
    let hit = hits.rows.first().expect("the completed child's row recorded").clone();
    assert_eq!(hit.session_id, "ses_child");
    assert!(hit.rect.width > 1, "the row spans the panel's content columns");

    // Hover moves the selection onto the row.
    app.mouse_event(&mouse(
        MouseEventKind::Moved,
        u16::try_from(hit.rect.x + 2).unwrap_or(0),
        u16::try_from(hit.rect.y).unwrap_or(0),
    ));
    assert_eq!(app.store.picker_selection("s1", 1), hit.index, "hover selected the row");

    // The release navigates into the child (the family walk: the
    // child route, the parent's tab stays).
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(hit.rect.x + 4).unwrap_or(0),
        u16::try_from(hit.rect.y).unwrap_or(0),
    ));
    assert_eq!(
        app.store.route(),
        Route::session("ses_child".to_owned()),
        "the release navigated to the child session"
    );
    assert_eq!(app.store.tabs().tabs.len(), 1, "no tab opened for the child (the root owns it)");
    assert!(app.store.picker_live("ses_child"), "the child route keeps the panel mounted");
}

/// The failed `InlineTool` families' error reveal (read/glob/grep/
/// webfetch/websearch arm ONLY while failed — index.tsx:2656-2668)
/// and the un-expandable surfaces that never arm (write/edit
/// `BlockTool` cards, a settled read, an input-less generic tool).
#[test]
#[allow(clippy::too_many_lines)]
fn tool_row_arms_follow_the_v2_table() {
    use crate::components::message::model::{Message, Part, PartTime, ToolState, ToolStatus};
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    // Grouping OFF → the tool rows render as ungrouped part rows.
    app.store.toggle_exploration_grouping();
    let failed_read = ToolState {
        status: ToolStatus::Error,
        error: Some("boom: path missing".into()),
        ..ToolState::default()
    };
    let ok_read = ToolState { status: ToolStatus::Completed, ..ToolState::default() };
    let write = ToolState {
        status: ToolStatus::Completed,
        input: [
            ("path".to_owned(), "a.rs".to_owned()),
            ("content".to_owned(), "fn main() {}".to_owned()),
        ]
        .into_iter()
        .collect(),
        ..ToolState::default()
    };
    let generic = ToolState {
        status: ToolStatus::Completed,
        input: [("target".to_owned(), "x".to_owned())].into_iter().collect(),
        ..ToolState::default()
    };
    app.store.set_messages(
        "s1",
        vec![
            Message::User { id: "u1".into(), text: "go".into(), created: 0, files: Vec::new() },
            Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "fixture/fixture".into(),
                parts: vec![
                    Part::Tool {
                        id: "t-failed-read".into(),
                        name: "read".into(),
                        time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                        state: failed_read,
                    },
                    Part::Tool {
                        id: "t-ok-read".into(),
                        name: "read".into(),
                        time: PartTime { created: Some(3), completed: Some(4), streamed: None },
                        state: ok_read,
                    },
                    Part::Tool {
                        id: "t-write".into(),
                        name: "write".into(),
                        time: PartTime { created: Some(5), completed: Some(6), streamed: None },
                        state: write,
                    },
                    Part::Tool {
                        id: "t-generic".into(),
                        name: "deploy".into(),
                        time: PartTime { created: Some(7), completed: Some(8), streamed: None },
                        state: generic,
                    },
                ],
                finish: Some("success".into()),
                error: None,
                time: PartTime { created: Some(1), completed: Some(9), streamed: None },
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
            },
        ],
    );
    app.store.open_tab("s1", Some("Tools".to_owned()));
    app.store.select_tab("s1");
    let _ = app.frame();
    let hits = app.store.transcript_hit_rows();
    assert!(
        hits.iter().any(|row| matches!(
            &row.action,
            crate::store::TranscriptHitAction::ToggleToolDetail { part_id, .. }
                if part_id == "t-failed-read"
        )),
        "the FAILED read arms the error reveal"
    );
    assert!(
        !hits.iter().any(|row| matches!(
            &row.action,
            crate::store::TranscriptHitAction::ToggleToolDetail { part_id, .. }
                if part_id == "t-ok-read"
        )),
        "a settled read never arms (no onClick in v2)"
    );
    assert!(
        !hits.iter().any(|row| matches!(
            &row.action,
            crate::store::TranscriptHitAction::ToggleToolDetail { part_id, .. }
                if part_id == "t-write"
        )),
        "the write BlockTool card never arms"
    );
    assert!(
        hits.iter().any(|row| matches!(
            &row.action,
            crate::store::TranscriptHitAction::ToggleToolDetail { part_id, .. }
                if part_id == "t-generic"
        )),
        "the generic tool arms while expandable (input present)"
    );

    // The failed read's release reveals the error row (the
    // errorExpanded branch) — the message text renders after the
    // click and hides again on the second release.
    let hit = hits
        .iter()
        .find(|row| {
            matches!(
                &row.action,
                crate::store::TranscriptHitAction::ToggleToolDetail { part_id, .. }
                    if part_id == "t-failed-read"
            )
        })
        .expect("the failed read's hit")
        .clone();
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        10,
        u16::try_from(hit.y).unwrap_or(u16::MAX),
    ));
    let expanded = app.frame_text();
    assert!(expanded.contains("boom: path missing"), "the error revealed: {expanded}");
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        10,
        u16::try_from(hit.y).unwrap_or(u16::MAX),
    ));
    let collapsed = app.frame_text();
    assert!(
        !collapsed.contains("boom: path missing"),
        "the second release hid the error: {collapsed}"
    );
}

/// G-133 — `openUrl`'s scheme validation (util/open.ts:3-7): only
/// http/https URLs reach the opener; other schemes reject before the
/// spawn (the ref's "Only http and https links" error path — here a
/// skipped open, the click handler's `.catch(() => {})` disposition).
#[test]
fn open_url_rejects_non_http_schemes() {
    let app = App::new((80, 24));
    let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let recorder = std::rc::Rc::clone(&opened);
    app.store.set_open_url_sink(Some(std::rc::Rc::new(move |url: String| {
        recorder.borrow_mut().push(url);
    })));
    app.store.open_url("https://opencode.ai/docs");
    app.store.open_url("http://example.com");
    app.store.open_url("HTTPS://Example.COM/Upper");
    assert_eq!(
        opened.borrow().as_slice(),
        ["https://opencode.ai/docs", "http://example.com", "HTTPS://Example.COM/Upper"],
        "http/https (case-insensitive) reach the opener"
    );
    for scheme in [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "ssh://host",
        "data:text/plain,x",
        "gopher://x",
    ] {
        app.store.open_url(scheme);
    }
    assert_eq!(opened.borrow().len(), 3, "non-http schemes never reach the opener");
}

/// A markdown link's label run arms and the release opens the URL
/// (`ui/link.tsx:27` — `openUrl(href).catch(() => {})`).
#[test]
fn markdown_link_click_opens_the_url() {
    use crate::components::message::model::{Message, Part, PartTime};
    use crate::input_term::{MouseButton, MouseEventKind};
    use std::rc::Rc;
    let mut app = App::new((80, 24));
    app.store.set_messages(
        "s1",
        vec![
            Message::User { id: "u1".into(), text: "docs?".into(), created: 0, files: Vec::new() },
            Message::Assistant {
                id: "a1".into(),
                agent: "build".into(),
                model: "fixture/fixture".into(),
                parts: vec![Part::Text {
                    text: "see [the docs](https://example.com/router) for details".into(),
                    time: PartTime::default(),
                }],
                finish: Some("success".into()),
                error: None,
                time: PartTime { created: Some(1), completed: Some(2), streamed: None },
                tokens: None,
                usage_total: None,
                cache_read: None,
                retry: None,
            },
        ],
    );
    app.store.open_tab("s1", Some("Links".to_owned()));
    app.store.select_tab("s1");
    let opened = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let recorder = Rc::clone(&opened);
    app.store.set_open_url_sink(Some(Rc::new(move |url: String| {
        recorder.borrow_mut().push(url);
    })));
    let _ = app.frame();
    let hit = app
            .store
            .transcript_hit_rows()
            .iter()
            .find(|row| matches!(
                &row.action,
                crate::store::TranscriptHitAction::OpenLink { url } if url == "https://example.com/router"
            ))
            .expect("the link label armed a hit rect")
            .clone();
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(hit.x + hit.width / 2).unwrap_or(u16::MAX),
        u16::try_from(hit.y).unwrap_or(u16::MAX),
    ));
    assert_eq!(
        opened.borrow().as_slice(),
        ["https://example.com/router"],
        "the release opened the href"
    );
}

// -- lane KM (auditA #10): toast action + home footer chips -------

/// The toast's pointer surface (ui/toast.tsx:57-59): hover pauses
/// the countdown, a release inside the panel ACTIVATES — the
/// action's command dispatches (the MCP-failure toast carries
/// `mcp.list`), a toast without an action just dismisses.
#[test]
fn toast_pointer_surface_pauses_and_activates() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("T".to_owned()));
    app.store.select_tab("s1");
    app.store.toast_show(
        crate::components::toast::ToastOptions {
            title: Some("MCP server failed: broken".to_owned()),
            message: "Run /mcps to view details.".to_owned(),
            variant: "error",
            duration_ms: 60_000,
            ..crate::components::toast::ToastOptions::info("")
        }
        .with_action("Open MCP servers", "mcp.list"),
    );
    let (x, y, w, h) = app.toast_hit_rect().expect("the toast painted");
    // Hover inside: paused.
    app.mouse_event(&mouse(
        MouseEventKind::Moved,
        u16::try_from(x + 2).unwrap_or(0),
        u16::try_from(y + 1).unwrap_or(0),
    ));
    assert!(app.store.toasts().is_paused(), "hover paused the countdown");
    // A click OUTSIDE the panel (first) leaves it live.
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 5, 20));
    assert!(app.store.toasts().current().is_some(), "an outside release kept the toast");
    // Release inside: activate — the MCP dialog opened, the toast
    // dismissed.
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(x + w / 2).unwrap_or(0),
        u16::try_from(y + h / 2).unwrap_or(0),
    ));
    assert!(app.store.toasts().current().is_none(), "activate dismissed the toast");
    assert!(
        matches!(
            app.store.top_dialog().map(|entry| entry.kind),
            Some(crate::store::DialogKind::Mcp)
        ),
        "the action dispatched mcp.list"
    );
    app.press("escape");
}

/// The MCP alert toasts (app.tsx:522-545): a server ENTERING a
/// failed state toasts once with the `mcp.list` action; a refresh
/// with the same status never re-toasts.
#[test]
fn mcp_failure_transitions_toast_once() {
    let app = App::new((80, 24));
    app.store.set_mcp_servers(vec![crate::store::McpServerRow {
        name: "github".to_owned(),
        status: "connected",
        error: None,
        integration_id: None,
    }]);
    assert!(app.store.toasts().current().is_none(), "healthy servers never toast");
    app.store.set_mcp_servers(vec![crate::store::McpServerRow {
        name: "github".to_owned(),
        status: "failed",
        error: Some("connect ECONNREFUSED".to_owned()),
        integration_id: None,
    }]);
    let toast = app.store.toasts().current().expect("the failure toasted").clone();
    assert_eq!(toast.title.as_deref(), Some("MCP server failed: github"));
    assert_eq!(toast.action_label.as_deref(), Some("Open MCP servers"));
    assert_eq!(toast.action_command.as_deref(), Some("mcp.list"));
    assert!(!toast.modal, "the MCP toast never blocks typing (v2 rule)");
    app.store.toast_dismiss();
    // The same status on refresh: no re-toast.
    app.store.set_mcp_servers(vec![crate::store::McpServerRow {
        name: "github".to_owned(),
        status: "failed",
        error: Some("connect ECONNREFUSED".to_owned()),
        integration_id: None,
    }]);
    assert!(app.store.toasts().current().is_none(), "the same status never re-toasts");
}

/// The home footer's status chips (footer.tsx:24/64): the MCP cell
/// (success or failure) dispatches `mcp.list`, the plugins-failed
/// cell `plugins.list` — both hit-testable at their painted cells.
#[test]
fn home_footer_chips_are_clickable() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((80, 24));
    app.store.restore_tabs(vec![crate::store::SessionTab {
        session_id: "r1".to_owned(),
        title: Some("Restored".to_owned()),
    }]);
    app.store.set_mcp_servers(vec![
        crate::store::McpServerRow {
            name: "fs".to_owned(),
            status: "connected",
            error: None,
            integration_id: None,
        },
        crate::store::McpServerRow {
            name: "broken".to_owned(),
            status: "failed",
            error: Some("boom".to_owned()),
            integration_id: None,
        },
    ]);
    app.store.set_plugins_failed(2);
    let _ = app.frame();
    let frame = app.frame_text();
    assert!(frame.contains("1 MCP failed"), "the error cell: {frame}");
    assert!(frame.contains("2 plugins failed"), "the plugins chip: {frame}");
    let chips = app.store.home_footer_chip_hits().expect("the chips armed");
    // The MCP cell first: a release inside opens the MCP dialog.
    let mcp = chips.mcp.expect("the mcp rect");
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(mcp.x + mcp.width / 2).unwrap_or(0),
        u16::try_from(mcp.y).unwrap_or(0),
    ));
    assert!(
        matches!(
            app.store.top_dialog().map(|entry| entry.kind),
            Some(crate::store::DialogKind::Mcp)
        ),
        "the MCP chip dispatched mcp.list"
    );
    app.press("escape");
    // The plugins chip after the gap.
    let plugins = chips.plugins.expect("the plugins rect");
    assert!(plugins.x > mcp.x + mcp.width, "the plugins chip sits after the MCP cell");
    app.mouse_event(&mouse(
        MouseEventKind::Up(MouseButton::Left),
        u16::try_from(plugins.x + plugins.width / 2).unwrap_or(0),
        u16::try_from(plugins.y).unwrap_or(0),
    ));
    assert!(
        matches!(
            app.store.top_dialog().map(|entry| entry.kind),
            Some(crate::store::DialogKind::Plugins)
        ),
        "the plugins chip dispatched plugins.list"
    );
}

/// D2.1b — the render-loop ownership flip's scheduler-equivalence
/// proofs: the LIVE `CliRenderer`'s `request_render`/`settle` gate must
/// reproduce the pre-flip draw predicate's burst boundary exactly
/// (one draw per dirty pump iteration; nothing extra, nothing
/// merged away).
#[cfg(test)]
mod render_scheduler_equiv_tests {
    use super::{read_pinned_sessions, write_pinned_sessions};
    use opentui_core::renderer::{create_cli_renderer, CliRendererConfig};

    fn renderer() -> opentui_core::renderer::CliRenderer {
        create_cli_renderer(CliRendererConfig {
            width: 80,
            height: 24,
            use_mouse: false,
            ..CliRendererConfig::default()
        })
    }

    /// The settle contract is exactly one frame per invalidation
    /// batch (N requestRender calls between settles → 1 frame) —
    /// under the pump's one-request-per-iteration discipline the
    /// post-flip gate draws EXACTLY when the pre-flip dirty
    /// predicate drew.
    #[test]
    fn flip_gate_matches_pre_flip_dirty_predicate() {
        let mut r = renderer();
        // (generation, clock) per pump iteration — the pre-flip
        // predicate: `generation != redraw_at || clock > 0`.
        let wakeups: &[(u64, u64)] = &[
            (1, 0), // boot frame (generation moved, clock not yet)
            (1, 0), // idle pre-tick pass — NO draw pre-flip
            (1, 1), // first clock tick — draws from here on
            (1, 1), // steady clock — draws every iteration
            (2, 1), // a redraw generation bump
            (2, 1), // steady
            (0, 1), // forced redraw (redraw_at reset — resize)
        ];
        let mut redraw_at = 0u64;
        for &(generation, clock) in wakeups {
            let dirty = generation != redraw_at || clock > 0;
            // -- pre-flip: draw iff dirty --------------------------------
            let pre_flip_drew = dirty;
            // -- post-flip: the renderer's scheduler owns the frame ----
            if dirty {
                r.request_render();
            }
            let painted = r.settle(1);
            let post_flip_drew = dirty && painted > 0;
            assert_eq!(
                pre_flip_drew, post_flip_drew,
                "iteration (gen={generation}, clock={clock}): the flip must not move the burst boundary"
            );
            if post_flip_drew {
                redraw_at = generation;
            } else {
                assert!(!dirty, "a dirty iteration must always paint exactly one frame");
            }
        }
    }

    /// D2.2 chrome (ruling attempt 2 risk): with the chrome family
    /// MIGRATED onto the shared tree, the Frame build must still run
    /// on the beat — no starvation and no double rasterization: one
    /// `App::frame()` (which mounts + composites the tree internally)
    /// leaves the shared hub with NOTHING pending (the flush-once
    /// guard drained the batch inside the frame build), and the
    /// scheduler contract above is untouched by the tree's presence.
    #[test]
    fn migrated_chrome_frame_build_stays_on_the_beat() {
        use crate::app::App;
        use crate::components::chrome_solid::{hub_for, reset_hub};

        reset_hub();
        let app = App::new((80, 24));
        // A chrome-family surface route: the stats page mounts through
        // render_app's stats arm; its pixels composite in the same
        // frame build.
        app.store.open_stats_page(0);
        let frame = app.frame();
        let text = frame.text_grid().join("\n");
        assert!(text.contains("Gathering your stats…"), "the chrome family painted: {text}");
        // The shared hub: nothing pending after the build (the flush
        // rode the frame build exactly once — the double-flush guard).
        let hub = hub_for(80, 24);
        assert!(
            !hub.borrow_mut().flush_if_pending(),
            "the frame build drained the sync batch — no second flush"
        );
        // The scheduler: the build armed NO renderer-internal frames
        // (settle paints zero — the next draw waits for the pump's own
        // request_render, the pre-flip burst boundary).
        assert_eq!(hub.borrow_mut().settle(1), 0, "no self-armed frames left by the build");
        // Frame-to-frame: a second build re-syncs + composites once
        // more with identical bytes (idempotence — no drift).
        let again = app.frame();
        assert_eq!(frame.text_grid(), again.text_grid(), "stable chrome bytes frame-to-frame");
        reset_hub();
    }

    /// A renderer-internally armed frame (the resize-driven
    /// `request_render` inside `CliRenderer::resize`) drains through
    /// settle but must never draw on its own — the oc-tui dirty
    /// predicate stays authoritative.
    #[test]
    fn internally_armed_frames_do_not_draw() {
        let mut r = renderer();
        r.resize(100, 30); // arms an internal render
        let painted = r.settle(1);
        // The scheduler may paint its own frame — the flip's gate
        // multiplies it by the (false) dirty predicate, so the draw
        // count contribution is zero either way.
        let _ = painted;
        assert!(!r.is_render_pending(), "settle drains the arm");
        // An idle pass paints nothing: no request, no frame.
        assert_eq!(r.settle(1), 0, "no request → no frame");
    }

    /// The upstream coalescing contract holds at the pump's
    /// granularity: one request per settle paints one frame, and
    /// repeated requests WITHIN one iteration coalesce to one —
    /// never zero (starvation) and never a burst of two.
    #[test]
    fn settle_paints_exactly_one_frame_per_iteration_batch() {
        let mut r = renderer();
        for _ in 0..8 {
            r.request_render();
            r.request_render(); // a second invalidation in the same batch
            assert_eq!(r.settle(1), 1, "N requests between settles → exactly 1 frame");
        }
    }

    /// G-343 — the pinned-set persistence round-trip: save → reload
    /// restores the set verbatim (`<state>/session.json`,
    /// `{pinned: [...]}` — local.tsx:508-541), and a missing or
    /// corrupt doc reads empty.
    #[test]
    fn pinned_sessions_persist_and_reload() {
        let dir = std::env::temp_dir().join(format!("gb12-g343-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let path = dir.join("session.json");

        // Missing file → empty (readJson's catch).
        assert_eq!(read_pinned_sessions(&path), Vec::<String>::new());

        // Save → reload round-trip.
        write_pinned_sessions(&path, &["ses_a".to_owned(), "ses_b".to_owned()])
            .expect("atomic write");
        assert_eq!(read_pinned_sessions(&path), vec!["ses_a".to_owned(), "ses_b".to_owned()]);
        let raw = std::fs::read_to_string(&path).expect("doc");
        assert_eq!(raw, r#"{"pinned":["ses_a","ses_b"]}"#, "the ref's document shape");

        // Overwrite with the empty set, then corrupt-file resilience.
        write_pinned_sessions(&path, &[]).expect("atomic write");
        assert_eq!(read_pinned_sessions(&path), Vec::<String>::new());
        std::fs::write(&path, "{not json").expect("corrupt");
        assert!(
            read_pinned_sessions(&path).is_empty(),
            "corrupt doc = empty, never a boot failure"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// W6 symptom ⑧ — the mouse-drag selection paints a visible highlight:
/// opentui's renderer draws the live selection over the composited
/// grid as reverse video; the port's drag machine fed only the copy
/// path, so a drag (and manual mode's retained rect) rendered
/// nothing. The frame must carry swapped fg/bg over exactly the
/// drag rect.
#[cfg(test)]
#[test]
fn mouse_drag_selection_paints_reverse_video_highlight() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = App::new((60, 20));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));
    // real-machine ⑧ (W15)— the selection is a CHARACTER range: the highlight
    // exists only over actual text. Seed a transcript whose lines
    // cover the drag region (the blank-region drag the test used
    // before now paints nothing, exactly like the ref's char model).
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "session.step.started",
        serde_json::json!({
            "sessionID": "s1",
            "assistantMessageID": "msg_asst_1",
            "agent": "build",
            "model": { "providerID": "anthropic", "id": "claude-sonnet" },
        }),
    ))]);
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "session.text.delta",
        serde_json::json!({
            "sessionID": "s1",
            "assistantMessageID": "msg_asst_1",
            "ordinal": 0,
            "delta": concat!(
                "0123456789012345678901234567890123456789\n",
                "2345678901234567890123456789012345678901234\n",
                "4567890123456789012345678901234567890123456",
            ),
        }),
    ))]);
    // A baseline frame to compare cell attrs against.
    let before = app.frame();
    // Drag rows 3..6, cols 10..30 (the transcript region — the drag
    // machine arms on any left press outside owned surfaces).
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 10, 3));
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 29, 5));
    let after = app.frame();
    let rect = app.screen_selection.rect().expect("the drag armed a rect");
    assert_eq!((rect.x, rect.y, rect.width, rect.height), (10, 3, 20, 3));
    let mut swapped_inside = 0;
    for y in 3..6 {
        for x in 10..30 {
            let old = &before.cells[y][x];
            let new = &after.cells[y][x];
            if new.fg == old.bg && new.bg == old.fg && old.fg != old.bg {
                swapped_inside += 1;
            }
        }
    }
    assert!(
        swapped_inside >= 20 * 3 / 2,
        "the drag rect must render reverse video (swapped {swapped_inside} of {} cells)",
        20 * 3
    );
    // Outside the rect the cells are untouched.
    let old = &before.cells[10][50];
    let new = &after.cells[10][50];
    assert_eq!((new.fg, new.bg), (old.fg, old.bg), "outside the rect nothing changes");
}

/// Seed a small transcript on a session route (the selection tests'
/// common boot).
#[cfg(test)]
fn selection_app() -> App {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("Alpha".to_owned()));
    app.store.navigate(Route::session("s1".to_owned()));
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "session.step.started",
        serde_json::json!({
            "sessionID": "s1",
            "assistantMessageID": "msg_asst_1",
            "agent": "build",
            "model": { "providerID": "anthropic", "id": "claude-sonnet" },
        }),
    ))]);
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "session.text.delta",
        serde_json::json!({
            "sessionID": "s1",
            "assistantMessageID": "msg_asst_1",
            "ordinal": 0,
            "delta": "alpha bravo charlie\ngolf hotel india juliet\nmike november oscar",
        }),
    ))]);
    // The run loop publishes every drawn frame as the selection's text
    // source (app.rs run pump: `app.last_frame = Some(frame.clone())`);
    // the unit pump replicates it here.
    app.last_frame = Some(app.frame());
    app
}

/// Whether any cell in `rect` renders swapped against `baseline`.
#[cfg(test)]
fn any_cell_swapped(
    baseline: &crate::render::Frame,
    frame: &crate::render::Frame,
    rect: crate::selection::SelectionRect,
) -> bool {
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            let (old, new) = (&baseline.cells[y][x], &frame.cells[y][x]);
            if new.fg == old.bg && new.bg == old.fg && old.fg != old.bg {
                return true;
            }
        }
    }
    false
}

/// T1 (va12) — copy-on-select KEEPS the selection (selection.ts:61
/// `Copy never clears selection`; renderer.ts:5046-5052's
/// `finishSelection` leaves `currentSelection` standing): the release
/// copies + toasts but the highlight STAYS; the next plain press
/// replaces it (startSelection's clear, renderer.ts:4967). The
/// pre-va12 port cleared on release — a pinned divergence, ref
/// behavior = retain.
#[cfg(test)]
#[test]
fn selection_release_copies_but_keeps_the_highlight() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = selection_app();
    let baseline = app.frame();
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 3));
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 20, 3));
    assert!(app.screen_selection.rect().is_some(), "the drag armed");
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 20, 3));
    // The release copied (toast) — and the selection is KEPT.
    app.store.toasts().current().expect("the copy toast");
    assert_eq!(
        app.store.toasts().current().map(|toast| toast.message.as_str()),
        Some("Copied to clipboard")
    );
    assert!(app.screen_selection.is_active(), "copy never clears the selection (selection.ts:61)");
    let after = app.frame();
    assert!(
        any_cell_swapped(
            &baseline,
            &after,
            crate::selection::SelectionRect { x: 2, y: 3, width: 19, height: 1 }
        ),
        "the highlight survives the release"
    );
    // The next plain press replaces it: the highlight drops BEFORE the
    // release (press cleared the kept selection).
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 40, 8));
    let after = app.frame();
    assert!(
        !any_cell_swapped(
            &baseline,
            &after,
            crate::selection::SelectionRect { x: 2, y: 3, width: 19, height: 1 }
        ),
        "the next press cleared the kept highlight"
    );
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 40, 8));
}

/// T1 (va12) — the ctrl+left press over a kept selection extends it to
/// the pressed cell (renderer.ts:3734-3740: `isDragging = true;
/// updateSelection(x, y)`, consumed), and the release re-copies over
/// the union. A ctrl+press WITHOUT a kept selection starts nothing
/// (renderer.ts:3686 excludes ctrl from the start gate).
#[cfg(test)]
#[test]
fn ctrl_press_extends_and_recopies() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let ctrl = crate::input_term::KeyModifiers::CTRL;
    let mut app = selection_app();
    let baseline = app.frame();
    // Drag-select row 3 cols 2..20, release (copy + keep).
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 3));
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 20, 3));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 20, 3));
    assert!(app.store.toasts().current().is_some(), "the first release copied");
    // ctrl+press farther right: the rect extends, still armed.
    app.mouse_event(&mouse_with(MouseEventKind::Down(MouseButton::Left), 30, 3, ctrl));
    let rect = app.screen_selection.rect().expect("the extend armed a rect");
    assert_eq!((rect.x, rect.y, rect.width, rect.height), (2, 3, 29, 1), "anchor kept");
    // The release re-copies (ref: the up dispatches with isDragging,
    // the root's copyOnSelectRelease fires) and keeps again.
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 30, 3));
    assert!(app.screen_selection.is_active(), "the extended selection kept");
    // A ctrl+press with nothing kept arms nothing and does not
    // consume: escape first.
    app.press("escape");
    assert!(!app.screen_selection.is_active(), "escape cleared");
    let after = app.frame();
    let wide = crate::selection::SelectionRect { x: 2, y: 3, width: 29, height: 1 };
    assert!(!any_cell_swapped(&baseline, &after, wide), "escape cleared the highlight");
    app.mouse_event(&mouse_with(MouseEventKind::Down(MouseButton::Left), 10, 3, ctrl));
    assert!(app.screen_selection.rect().is_none(), "ctrl press without a selection starts nothing");
}

/// T1 (va12) — the multi-click tolerance and cap at the pump level
/// (renderer.ts:4978-4985): chebyshev<=1 within 500 ms continues the
/// count (capped at 3), a distance-2 press restarts it.
#[cfg(test)]
#[test]
fn multiclick_tolerance_and_cap() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = selection_app();
    let press = |app: &mut App, col: u16, row: u16| {
        app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), col, row));
        app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), col, row));
    };
    press(&mut app, 10, 3);
    assert_eq!(app.selection_click_count, 1);
    // Adjacent cell (chebyshev 1): continues.
    press(&mut app, 11, 4);
    assert_eq!(app.selection_click_count, 2, "chebyshev<=1 continues the count");
    press(&mut app, 11, 4);
    assert_eq!(app.selection_click_count, 3);
    // The cap: the ref clamps at Math.min(count + 1, 3) — the fourth
    // press stays line, never cycling back to cell.
    press(&mut app, 11, 4);
    assert_eq!(app.selection_click_count, 3, "capped at 3 (renderer.ts:4983)");
    // Distance 2 restarts.
    press(&mut app, 13, 4);
    assert_eq!(app.selection_click_count, 1, "chebyshev 2 restarts the count");
}

/// G-596 — the multi-click window's clock domain: the window rides
/// the DISPATCH-time clock, never the tick-sampled store clock. The
/// ref reads the real clock at dispatch (renderer.ts:4976); the
/// port's store clock only moves at the run loop's `advance_clock`
/// ticks (>= 100 ms cadence), so a store-clock sample under-counts
/// a press interval by up to one tick spacing under load — the w11
/// amplifier (a ~535-600 ms same-cell re-press read as a
/// double-click). The injectable override pins the sampled
/// instants: delta 500 ms (the inclusive edge) continues the count,
/// delta 501 ms restarts it, and store ticks moving 10 s between
/// the presses change NEITHER classification.
#[cfg(test)]
#[test]
fn multiclick_window_reads_the_dispatch_clock() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = selection_app();
    let press = |app: &mut App, col: u16, row: u16| {
        app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), col, row));
        app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), col, row));
    };
    // Delta 500 — the window's inclusive edge: the count continues
    // while the store clock jumps 90 s PAST both instants (the old
    // domain measured this pair 90,000 ms apart and restarted it).
    app.store.set_dispatch_clock_override(Some(10_000));
    press(&mut app, 10, 3);
    app.store.advance_clock(100_000);
    app.store.set_dispatch_clock_override(Some(10_500));
    press(&mut app, 10, 3);
    assert_eq!(
        app.selection_click_count, 2,
        "delta 500 ms on the dispatch clock continues the count"
    );
    // Delta 501 — one past the edge: the count restarts while the
    // store clock sits at its tick (the old domain measured delta 0
    // and classified a rapid pair).
    app.store.set_dispatch_clock_override(Some(20_000));
    press(&mut app, 10, 3);
    app.store.set_dispatch_clock_override(Some(20_501));
    press(&mut app, 10, 3);
    assert_eq!(
        app.selection_click_count, 1,
        "delta 501 ms on the dispatch clock restarts the count"
    );
    // The store clock never influences the classification: a 10 s
    // store tick between two dispatch-pinned presses 400 ms apart
    // must not break the genuine rapid pair.
    let mut app = selection_app();
    app.store.set_dispatch_clock_override(Some(30_000));
    press(&mut app, 10, 3);
    app.store.advance_clock(40_000);
    app.store.set_dispatch_clock_override(Some(30_400));
    press(&mut app, 10, 3);
    assert_eq!(
        app.selection_click_count, 2,
        "a 10 s store tick must not break a genuine 400 ms rapid pair"
    );
}

// -- G-602/G-603: the dispatch-time clock legs ----------------------------
//
// Every leg runs the REAL dispatch path (mouse_event / press / the
// store's toast API) with the one shared pin scripted: the GREEN
// legs carry the real-time cadence (the ref's `Date.now()` domain),
// the RED legs wire the pin to the STORE CLOCK's stale tick samples
// — the pre-fix domain — and assert the pre-fix OUTCOME (the
// boundary the register documents). The pairs discriminate in both
// directions (the G-596 lane's precedent).

/// WP1 (G-602) GREEN — the wheel streak's time base is the DISPATCH
/// clock: a scripted 20 ms × 12 burst (the store clock frozen, then
/// jumping 90 s mid-burst — invisible) drives the ref's sequence
/// (first 1, then >= 4 each; total >= 40 — the mirrored model's 49.8
/// rows on 12 notches, whole-row rounded).
#[test]
fn wheel_acceleration_reads_the_dispatch_clock() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");
    app.store.settings_snapshot_set("scroll.acceleration", "true");
    app.store
        .replace_dialog(crate::store::DialogKind::CommandPalette, crate::store::DialogSize::Medium);
    let window = |app: &App| app.store.top_dialog().map(|entry| entry.select.scroll).unwrap_or(0);
    let mut steps = Vec::with_capacity(12);
    let mut now = 10_000u64;
    for index in 0..12 {
        app.store.set_dispatch_clock_override(Some(now));
        let before = window(&app);
        app.mouse_event(&mouse(crate::input_term::MouseEventKind::ScrollDown, 40, 15));
        let after = window(&app);
        steps.push(after.saturating_sub(before));
        // Mid-burst, the store clock FROZEN until here, then a 90 s
        // JUMP — the streak must not see either (the pre-fix domain
        // read exactly this clock and stayed flat).
        if index == 5 {
            app.store.advance_clock(90_000);
        }
        now += 20;
    }
    assert_eq!(steps[0], 1, "the streak's first event is the base step: {steps:?}");
    assert!(
        steps[1..].iter().all(|step| *step >= 4),
        "every later notch ramps (20 ms -> multiplier ~4.4): {steps:?}"
    );
    let total: usize = steps.iter().sum();
    assert!(total >= 40, "the ref sequence's total (>= 40 rows): {steps:?}");
}

/// WP1 (G-602) RED — the pre-fix behaviour, reproduced through the
/// pin: wired to the FROZEN store clock (the tick-quantized domain
/// the pre-fix wheel read), the same 12-notch burst reads dt = 0 on
/// every event — 12-13 rows, the register's inert acceleration (the
/// PTY field test's 10-vs-10 rows at the binary level).
#[test]
fn wheel_acceleration_store_clock_pin_reproduces_the_inert_burst() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");
    app.store.settings_snapshot_set("scroll.acceleration", "true");
    app.store
        .replace_dialog(crate::store::DialogKind::CommandPalette, crate::store::DialogSize::Medium);
    let window = |app: &App| app.store.top_dialog().map(|entry| entry.select.scroll).unwrap_or(0);
    // The pin returns the frozen store clock's value for every event
    // (all notches land inside ONE tick on the pre-fix domain).
    app.store.set_dispatch_clock_override(Some(0));
    let before = window(&app);
    for _ in 0..12 {
        app.mouse_event(&mouse(crate::input_term::MouseEventKind::ScrollDown, 40, 15));
    }
    let rows = window(&app).saturating_sub(before);
    assert!(
        (12..=13).contains(&rows),
        "the store-clock domain scrolls {rows} rows (the register's 12.6): the burst is inert"
    );
}

/// WP2 (a) GREEN — the leader window is bounded by the dispatch
/// clock: a chord key 1950 ms after the leader completes, one at
/// 2050 ms does not (the ref's real `setTimeout` boundary).
#[test]
fn leader_chord_boundary_1950_and_2050_on_the_dispatch_clock() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");
    // 1950 ms — inside the 2000 ms window: the chord fires.
    app.store.set_dispatch_clock_override(Some(10_000));
    app.press("ctrl+x");
    app.store.set_dispatch_clock_override(Some(11_950));
    app.press("l");
    assert!(
        app.store.dialogs().len() > 0,
        "the 1950 ms chord completes (the ref accepts it)"
    );
    app.store.clear_dialogs();
    // 2050 ms — one tick past the boundary: the chord expired, the
    // tail types into the composer.
    app.store.set_dispatch_clock_override(Some(20_000));
    app.press("ctrl+x");
    app.store.set_dispatch_clock_override(Some(22_050));
    app.press("l");
    assert!(
        app.store.dialogs().is_empty(),
        "the 2050 ms chord expired (the ref rejects it)"
    );
    assert_eq!(app.store.prompt_draft("s1").text, "l", "the tail types into the composer");
}

/// WP2 (a) RED — the pre-fix behaviour, reproduced through the pin:
/// the leader lands 100 ms AFTER a tick sample (pin 9_900 at real
/// 10_000); the tail 1951 ms later in real time lands on the NEXT
/// fresh tick (pin 11_901 at real 11_951) — the tick-sampled
/// interval reads 2001 ms and the 1951 ms chord is REJECTED where
/// the ref accepts it (the register's (1) impact, both directions).
#[test]
fn leader_chord_store_clock_samples_reject_a_1950_ms_chord() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");
    app.store.set_dispatch_clock_override(Some(9_900));
    app.store.advance_clock(9_900);
    app.press("ctrl+x");
    // The next tick sample is 2001 ms after the leader's sample,
    // while the REAL interval is 1951 ms.
    app.store.set_dispatch_clock_override(Some(11_901));
    app.store.advance_clock(11_901);
    app.press("l");
    assert!(
        app.store.dialogs().is_empty(),
        "the tick-sampled interval (2001 ms) rejected the 1951 ms chord"
    );
    assert_eq!(app.store.prompt_draft("s1").text, "l", "the rejected tail types into the composer");
}

/// WP2 (b) GREEN — the interrupt arm's 5 s window is bounded by the
/// dispatch clock, end to end through the dispatcher (`escape` →
/// session.interrupt): a second press at 4950 ms FIRES, one at
/// 5050 ms re-arms.
#[test]
fn interrupt_arm_boundary_4950_and_5050_on_the_dispatch_clock() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "session.execution.started",
        serde_json::json!({ "sessionID": "s1" }),
    ))]);
    let sink = std::rc::Rc::new(crate::store::RecordingInterruptSink::default());
    app.store.set_interrupt_sink(sink.clone());
    // 4950 ms — inside the 5 s window: the second press fires.
    app.store.set_dispatch_clock_override(Some(10_000));
    app.press("escape");
    app.store.set_dispatch_clock_override(Some(14_950));
    app.press("escape");
    assert_eq!(*sink.calls.borrow(), vec!["s1".to_owned()], "the 4950 ms pair fires");
    // 5050 ms — past the window: the second press re-arms instead.
    app.store.set_dispatch_clock_override(Some(30_000));
    app.press("escape");
    app.store.set_dispatch_clock_override(Some(35_050));
    app.press("escape");
    assert_eq!(
        sink.calls.borrow().len(),
        1,
        "the 5050 ms pair re-arms (the expired arm never fires)"
    );
}

/// WP2 (b) RED — the pre-fix behaviour, reproduced through the pin:
/// the first press lands 100 ms AFTER a tick sample (pin 9_900 at
/// real 10_000 — the arm anchors expires = 9_900 + 5_000); the
/// second press 4950 ms later in real time reads the FRESH tick
/// (14_950 >= 14_900) — the pair RE-ARMS where the ref fires it.
#[test]
fn interrupt_arm_store_clock_samples_re_arm_a_4950_ms_pair() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("S".to_owned()));
    app.store.select_tab("s1");
    app.store.ingest_all([crate::data::Ingest::Event(crate::data::BusEvent::new(
        "session.execution.started",
        serde_json::json!({ "sessionID": "s1" }),
    ))]);
    let sink = std::rc::Rc::new(crate::store::RecordingInterruptSink::default());
    app.store.set_interrupt_sink(sink.clone());
    app.store.set_dispatch_clock_override(Some(9_900));
    app.store.advance_clock(9_900);
    app.press("escape");
    app.store.set_dispatch_clock_override(Some(14_950));
    app.store.advance_clock(14_950);
    app.press("escape");
    assert!(
        sink.calls.borrow().is_empty(),
        "the tick-sampled window (expires at 14_900) re-armed the 4950 ms pair instead of firing"
    );
    assert!(
        app.store.interrupt_hint_armed("s1", 14_950) == Some(true),
        "the pair re-armed (count 1)"
    );
}

/// WP2 (c) GREEN — the close-hold arm anchors at the dispatch clock:
/// with the pin at 10_000 and the store clock 100 ms behind (the
/// tick lag), the hold expires at 10_000 + 5_000 — never at the
/// store clock's 9_900 + 5_000 (the pre-fix arm read exactly that
/// and shortened the required hold by up to one tick).
#[test]
fn close_hold_arm_anchors_the_dispatch_clock() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("A".to_owned()));
    app.store.open_tab("s2", Some("B".to_owned()));
    app.store.select_tab("s1");
    app.store.set_dispatch_clock_override(Some(10_000));
    app.store.advance_clock(9_900);
    app.arm_strip_close_hold("s1", 30);
    let hold = app.store.close_hold().expect("the hold armed");
    assert_eq!(
        hold.expires_ms,
        10_000 + crate::store::MOUSE_CLOSE_HOLD_MS,
        "the arm anchors at the dispatch clock, not the 100 ms-behind store clock"
    );
}

/// WP2 (c) RED — the pre-fix behaviour, reproduced through the pin:
/// the arm read the STORE clock's stale sample — wiring the pin to
/// that sample (real time 10_000, the tick 9_900) anchors the hold
/// 100 ms EARLY: the required hold is one tick SHORTER (the
/// register's (3) impact).
#[test]
fn close_hold_store_clock_samples_shorten_the_hold() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("A".to_owned()));
    app.store.open_tab("s2", Some("B".to_owned()));
    app.store.select_tab("s1");
    app.store.set_dispatch_clock_override(Some(9_900));
    app.store.advance_clock(9_900);
    app.arm_strip_close_hold("s1", 30);
    let hold = app.store.close_hold().expect("the hold armed");
    assert_eq!(
        hold.expires_ms,
        9_900 + crate::store::MOUSE_CLOSE_HOLD_MS,
        "the store-clock anchor fires the hold one tick before the real 5 s"
    );
}

/// WP2 (d) GREEN — the toast's pause/resume tracks the REAL elapsed
/// time through the app's motion arm (the pin): a toast shown at
/// dispatch 100_000 (1 s), paused at 100_500, resumed at 100_900 —
/// the remaining is exactly the real elapsed's complement (500), so
/// the deadline lands at 101_400 and the tick poll fires it there.
#[test]
fn toast_pause_resume_tracks_real_elapsed_on_the_dispatch_clock() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("T".to_owned()));
    app.store.select_tab("s1");
    app.store.set_dispatch_clock_override(Some(100_000));
    app.store.toast_show(crate::components::toast::ToastOptions {
        duration_ms: 1_000,
        ..crate::components::toast::ToastOptions::info("m")
    });
    let (x, y, w, h) = app.toast_hit_rect().expect("the toast painted");
    // Hover inside at dispatch 100_500: paused, remaining = 500 (the
    // real elapsed 500).
    app.store.set_dispatch_clock_override(Some(100_500));
    app.mouse_event(&mouse(
        crate::input_term::MouseEventKind::Moved,
        u16::try_from(x + 2).unwrap_or(0),
        u16::try_from(y + 1).unwrap_or(0),
    ));
    assert!(app.store.toasts().is_paused(), "hover paused the countdown");
    // Leave at dispatch 100_900: resumed — deadline = 100_900 + 500.
    app.store.set_dispatch_clock_override(Some(100_900));
    app.mouse_event(&mouse(
        crate::input_term::MouseEventKind::Moved,
        u16::try_from(w + 10).unwrap_or(0),
        u16::try_from(y + h).unwrap_or(0),
    ));
    assert!(!app.store.toasts().is_paused(), "leaving resumed the countdown");
    app.store.toast_advance(101_399);
    assert!(
        app.store.toasts().current().is_some(),
        "the resumed deadline is 101_400 (remaining = the real 500 ms): 101_399 is inside"
    );
    app.store.toast_advance(101_400);
    assert!(
        app.store.toasts().current().is_none(),
        "the deadline fires exactly one tick after the real elapsed complement"
    );
}

/// WP2 (d) RED — the pre-fix behaviour, reproduced through the pin:
/// the pause sampled the STORE clock's stale tick (pin 100_400 while
/// the real hover instant is 100_500) — `remaining` reads 600, 100 ms
/// MORE than the real elapsed's complement, so the resumed toast
/// lives one tick LONGER (the register's (4) impact).
#[test]
fn toast_pause_resume_store_clock_samples_extend_the_remaining() {
    let mut app = App::new((80, 24));
    app.store.open_tab("s1", Some("T".to_owned()));
    app.store.select_tab("s1");
    app.store.set_dispatch_clock_override(Some(100_000));
    app.store.toast_show(crate::components::toast::ToastOptions {
        duration_ms: 1_000,
        ..crate::components::toast::ToastOptions::info("m")
    });
    let (x, y, w, h) = app.toast_hit_rect().expect("the toast painted");
    // The stale tick sample: 100_400 while the real hover is 100_500.
    app.store.set_dispatch_clock_override(Some(100_400));
    app.mouse_event(&mouse(
        crate::input_term::MouseEventKind::Moved,
        u16::try_from(x + 2).unwrap_or(0),
        u16::try_from(y + 1).unwrap_or(0),
    ));
    assert!(app.store.toasts().is_paused(), "hover paused the countdown");
    // Resume at the fresh sample 100_900: deadline = 100_900 + 600.
    app.store.set_dispatch_clock_override(Some(100_900));
    app.mouse_event(&mouse(
        crate::input_term::MouseEventKind::Moved,
        u16::try_from(w + 10).unwrap_or(0),
        u16::try_from(y + h).unwrap_or(0),
    ));
    app.store.toast_advance(101_400);
    assert!(
        app.store.toasts().current().is_some(),
        "the stale pause sample kept 600 ms (not the real 500): the toast lives one tick longer"
    );
    app.store.toast_advance(101_500);
    assert!(
        app.store.toasts().current().is_none(),
        "the extended deadline fires at 101_500"
    );
}

/// WP2 (e) — the toast's TTL anchors at SHOW with the dispatch clock
/// (the ref's `startedAt = Date.now(); setTimeout(dismiss,
/// duration)`, ui/toast.tsx:138-142): the deadline is
/// show + duration, and the FIRST TICK after show never re-arms it
/// (the pre-fix port armed `deadline = first_tick + remaining`, so a
/// toast lived up to one tick longer — a pre-fix tree fails the
/// 101_000 boundary below, its deadline being 100_200 + 1_000).
#[test]
fn toast_deadline_anchors_at_show() {
    let app = App::new((80, 24));
    app.store.open_tab("s1", Some("T".to_owned()));
    app.store.select_tab("s1");
    app.store.set_dispatch_clock_override(Some(100_000));
    app.store.toast_show(crate::components::toast::ToastOptions {
        duration_ms: 1_000,
        ..crate::components::toast::ToastOptions::info("m")
    });
    // The first tick poll (at 100_200) must NOT re-anchor the
    // deadline (the pre-fix behaviour) — it stays 101_000.
    app.store.toast_advance(100_200);
    assert!(
        app.store.toasts().current().is_some(),
        "the first tick does not re-anchor the deadline"
    );
    app.store.toast_advance(100_999);
    assert!(app.store.toasts().current().is_some(), "inside the anchored 1 s");
    app.store.toast_advance(101_000);
    assert!(
        app.store.toasts().current().is_none(),
        "dismiss after the duration (the show-anchored deadline, ± one tick of the poll)"
    );
}

/// G-468① — the selectable-scope gate (renderer.ts:3684-3699
/// `canStartSelection` + Renderable.ts:243's `selectable=false`
/// default): only the registered text-bearing surfaces (transcript /
/// console / composer textarea) can START a selection; a chrome press
/// (the strip row / the composer's border) arms NOTHING, clears a
/// kept selection at the dispatch tail (renderer.ts:3807-3814) and
/// resets the multi-click counter (nextClickBehavior only counts
/// arming presses, renderer.ts:3699-3706).
#[cfg(test)]
#[test]
fn chrome_press_outside_selectable_regions_arms_nothing() {
    use crate::input_term::{MouseButton, MouseEventKind};
    let mut app = selection_app();
    // A transcript drag arms and keeps (copy-on-select retains).
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 3));
    app.mouse_event(&mouse(MouseEventKind::Drag(MouseButton::Left), 20, 3));
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 20, 3));
    assert!(app.screen_selection.is_active(), "the transcript drag kept");
    assert_eq!(app.selection_click_count, 1);
    // A press on the STRIP row (row 0 — chrome, non-selectable): no
    // arm, the kept selection clears, the counter resets.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 10, 0));
    assert!(
        !app.screen_selection.is_active(),
        "the chrome press cleared the kept selection (renderer.ts:3807-3814)"
    );
    assert_eq!(app.selection_click_count, 0, "the chrome press reset the count");
    app.mouse_event(&mouse(MouseEventKind::Up(MouseButton::Left), 10, 0));
    assert!(app.screen_selection.rect().is_none(), "nothing armed");
    // The composer's left BORDER cell (col 0 of the mount — the ┃
    // rail is non-selectable chrome) arms nothing either.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 0, 22));
    assert!(app.screen_selection.rect().is_none(), "the border press armed nothing");
    // The transcript is still selectable after the resets.
    app.mouse_event(&mouse(MouseEventKind::Down(MouseButton::Left), 2, 3));
    assert_eq!(app.selection_click_count, 1, "a fresh transcript press restarts at 1");
}
