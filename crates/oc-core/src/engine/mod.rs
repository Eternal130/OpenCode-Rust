//! The oc-core composition root (`Engine`) — the Phase 5 wave 0
//! integration surface (oracle gate 5, finding 2).
//!
//! `Engine::boot` assembles the process-wide services (database with
//! migrations, durable bus with projectors registered, provider catalog,
//! tool-output budget) and `Engine::location` assembles per-location
//! [`LocationServices`] bundles:
//!
//! - the location graph through [`crate::location_services::LocationServiceMap`]
//!   with REAL ports (per-location permission close, forms close, rpc
//!   close, session interruptor, config generation) — the Phase 3
//!   placeholder ports are gone;
//! - `ToolServices` + `builtin_plugins()` in the supervisor's **pre**
//!   slot (v2 internal.ts order), plus the shell / skill / question /
//!   webfetch / websearch / opencode / mcp-resource / subagent tool
//!   plugins and the agent-seeding plugin;
//! - the MCP registry (config-sourced, reconciled asynchronously) + the
//!   tool-registry bridge;
//! - `FormsService` with the bus, the shell service, jobs (+`CancelJobs`
//!   wired into `SessionExecution`), and the session environment;
//! - the config-lane `SkillTable` ([`skills::ConfigSkillTable`]);
//! - the AGENTS.md [`instructions::SessionInstructions`] production
//!   injection (in-flight claim + ledger + `session.synthetic`);
//! - `SessionRunner::with_snapshot` over the git snapshot store;
//!   `SessionExecution` over the real drain; `RouteLlmClient` (or an
//!   injected test client) + the catalog-driven model resolver — resolved
//!   PER LOCATION (config overlay first, engine-level bindings second).
//!
//! Server-shaped operations (prompt, interrupt, revert, list/messages,
//! permission ask/reply, forms, event subscribe, compact) live on
//! [`Engine`] as thin, typed wrappers Phase 5 handlers hang on.
//!
//! Graph note: the boot map's own `get_or_build` would build a blank
//! graph (its supervisor has no plugins); the engine is the only entry
//! point and builds each location's graph over per-location globals —
//! carrying that location's plugin supervisor and ports — then hands it
//! to the map ([`LocationServiceMap::adopt`]), which stays the lifecycle
//! authority (invalidate / shutdown / TTL sweeper).

#![allow(
    clippy::must_use_candidate, // ownership snapshots are queries
    clippy::needless_pass_by_value, // constructors consume their parts
    clippy::too_many_lines, // the assembly table mirrors the v2 layer graph
    clippy::match_same_arms,
    clippy::redundant_closure,
    clippy::redundant_closure_for_method_calls,
    clippy::option_if_let_else,
    clippy::if_not_else,
    clippy::items_after_statements,
    clippy::map_unwrap_or,
    clippy::uninlined_format_args,
    clippy::type_complexity, // hook/executor seams match the lib's
    clippy::large_enum_variant,
    clippy::struct_field_names,
    clippy::unnested_or_patterns,
    clippy::single_match_else,
    clippy::len_without_is_empty,
    clippy::module_name_repetitions,
    clippy::result_large_err,
    clippy::doc_markdown, // TS identifiers in prose stay unquoted
    clippy::format_push_string,
    clippy::trivially_copy_pass_by_ref,
    clippy::significant_drop_tightening, // assembly order is deliberate
    clippy::large_futures, // boot/assemble mirror the v2 layer composition
    clippy::option_option,
    clippy::assert_is_empty,
    clippy::match_wildcard_for_single_variants,
    clippy::semicolon_if_nothing_returned,
    clippy::format_collect,
    clippy::default_trait_access,
    clippy::ignored_unit_patterns,
    clippy::duration_suboptimal_units,
    clippy::explicit_iter_loop,
    clippy::manual_let_else,
    clippy::unnecessary_wraps,
    clippy::ref_option,
    clippy::unused_async,
    clippy::needless_borrow,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::min_ident_chars,
    clippy::unreadable_literal,
    clippy::similar_names,
    clippy::unused_async_trait_impl,
    clippy::unused_self,
    clippy::doc_lazy_continuation,
    clippy::elidable_lifetime_names,
    clippy::question_mark // the early-return shape mirrors the TS branch
)]

pub mod commands;
pub mod instructions;
pub mod resolver;
pub mod skills;
pub mod skills_url;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_subagent_flow;
pub mod warming;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use oc_schema::id::SessionId;
use oc_util::determinism::{Clock, IdGen, RngSource, SchemaIdGen, SystemClock, SystemRng};

use crate::bus::{Bus, BusOptions, Subscription};
use crate::config::{self, managed_policy, GlobalDirs, Loader};
use crate::database::Database;
use crate::forms::Forms;
use crate::hooks::{InternalPlugin, PluginSupervisor};
use crate::jobs::Jobs;
use crate::location::{
    BootError, ConfigCache, FormsPort, LocationGraph, LocationRef, PermissionPending,
    SessionInterruptor,
};
use crate::location_services::{GlobalServices, LocationServiceMap};
use crate::mcp::McpRegistry;
use crate::permission::{Permission, ReplyInput};
use crate::provider_catalog::facade::{FacadeContext, ModelConnection};
use crate::provider_catalog::{providers_from_config, Catalog};
use crate::session::execution::{InterruptOptions, SessionExecution};
use crate::session::inbox::SessionInbox;
use crate::session::projector::install_projectors;
use crate::session::runner::compaction::SessionCompaction;
use crate::session::runner::context::{ContextDeps, McpServerRaw, McpToolSummary, SessionContext};
use crate::session::runner::drain::SessionRunner;
use crate::session::runner::model_request::{AppMetadata, SessionModelRequest};
use crate::session::runner::prompt_prepare::PromptPrepare;
use crate::session::runner::title::SessionTitle;
use crate::session::runner::{
    LlmClient, ModelResolver, ResolvedModel, RouteLlmClient, SessionGenerate,
};
use crate::session::store::{CreateInput, ListInput, MessagesInput, SessionStore};
use crate::session::subagent_job::SubagentJob;
use crate::shell::Shell;
use crate::snapshot::SnapshotService;
use crate::subagent::ChildExecution;
use crate::tool::shell::{ShellToolServices, SyntheticPublisher};
use crate::tool::skill::SkillTable;
use crate::tool::{
    self, opencode_tools, question, skill as skill_tool, webfetch, websearch, ToolServices,
};
use crate::tool_output::ToolOutput;
use oc_ai::route::SharedTransport;

// ===========================================================================
// Options
// ===========================================================================

/// Engine boot options; every field has a production default except the
/// filesystem roots.
// The options struct intentionally reads as a flat settings bag (one
// field per composition-root switch); the bool count mirrors the
// switch set rather than a state machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone)]
pub struct EngineOptions {
    /// Global data root (`<data>/opencode.db`, tool-output spills,
    /// snapshot stores, shell captures).
    pub data_root: PathBuf,
    /// Home directory (`~` expansion + config discovery).
    pub home: PathBuf,
    /// Provider catalog (default: the embedded models.dev snapshot).
    pub catalog: Arc<Catalog>,
    /// Whether to spawn the models-dev refresh loop (v2 `Options.fetch`,
    /// models-dev.ts:431). Off by default in [`EngineOptions::new`] —
    /// the production server composition root opts in; direct engine
    /// boots (tests) stay hermetic with the frozen snapshot.
    pub catalog_fetch: bool,
    /// Remote catalog base override (v2 `Options.url`; default
    /// `https://models.opencode.ai`).
    pub catalog_url: Option<String>,
    /// Injectable clock/ids/rng (tests).
    pub clock: Arc<dyn Clock>,
    pub ids: Arc<dyn IdGen>,
    pub rng: Arc<dyn RngSource>,
    /// The LLM client (default: [`RouteLlmClient`]; tests script TestLlm).
    pub llm: Option<Arc<dyn LlmClient>>,
    /// The model resolver (default: catalog-driven over the facade).
    pub model_resolver: Option<Arc<dyn ModelResolver>>,
    /// User provider connections (config `provider.<id>` settings).
    pub connections: BTreeMap<String, ModelConnection>,
    /// User-defined custom providers (config `provider.<id>` with baseURL).
    pub custom_providers: Vec<crate::provider_catalog::facade::CustomProvider>,
    /// Default model selection (config `model`).
    pub default_model: Option<oc_schema::config::ModelSelection>,
    /// Whether to spawn the activity TTL sweeper (default true).
    pub activity_sweeper: bool,
    /// File-retention sweep settings (G-14): how often the tool-output +
    /// shell-capture retention sweeps run. Default hourly (the previous
    /// hardcoded cadence); the server composition root seeds it from
    /// `experimental.file_retention.cleanup_interval`.
    pub file_retention: crate::file_retention::FileRetentionSettings,
    /// G-33 — the effective `tool_output` budget (`max_lines` /
    /// `max_bytes`): seeds [`crate::tool_output::ToolOutput::configure`]
    /// at boot and every location's shell capture truncation. Default
    /// keeps the compile-time 2000-line / 50 KiB budget; the server
    /// composition root seeds it from the `tool_output` config key.
    pub tool_output_limits: crate::tool_output::Limits,
    /// Whether the file-watcher service runs (v2 `Watcher` options
    /// `enabled`; the server's `fs.filewatcher` flag). Default true; off
    /// boots a disabled watcher whose subscriptions end immediately.
    pub file_watcher: bool,
    /// G-375① — whether durable publishes insert `event` table rows
    /// (v2 `BusOptions.persist`, bus.ts:203 `options?.persist ?? false`;
    /// the server's `ServerOptions.events.persist` switch —
    /// server/options.ts:22-24 → routes.ts:118). The port defaults ON
    /// (its event-log reads are load-bearing; the ref's CLI leaves the
    /// option unset and only workerd pins `true`); the server
    /// composition root exposes the embedder opt-out.
    pub event_persistence: bool,
    /// The Code Mode interpreter seam. When present, every location
    /// registers the synthesized `execute` tool and code-mode-eligible
    /// tools (MCP, plugin tools) become invisible-direct behind it
    /// (v2's default surface). Absent ⇒ today's flat tool list.
    pub code_mode_runtime: Option<Arc<dyn crate::tool::codemode::CodeModeRuntime>>,
    /// The hard wall-clock bound on one `execute` program (default
    /// 120 s; v2 leaves program timeout unset by default — the port
    /// keeps the wave-1 "every bridge call bounded" rule).
    pub code_mode_timeout: std::time::Duration,
    /// The plugin registration source (the wave-12 production seam):
    /// each location's assembly applies its agents + tool
    /// registrations natively. `None` = no plugin host attached.
    pub plugin_source: Option<Arc<dyn crate::plugin_apply::LocationPluginSource>>,
    /// The app identity stamping the request User-Agent
    /// (`opencode/<channel>/<version>/<name>`, app.ts:24-26). Defaults to
    /// [`AppMetadata::detected`]
    /// (the workspace version pin + the one channel source).
    pub app: AppMetadata,
}

impl EngineOptions {
    /// Options over explicit roots.
    #[must_use]
    pub fn new(data_root: PathBuf, home: PathBuf) -> Self {
        Self {
            data_root,
            home,
            catalog: Arc::new(Catalog::embedded().clone()),
            catalog_fetch: false,
            catalog_url: None,
            clock: Arc::new(SystemClock),
            ids: Arc::new(SchemaIdGen::production()),
            rng: Arc::new(SystemRng),
            llm: None,
            model_resolver: None,
            connections: BTreeMap::new(),
            custom_providers: Vec::new(),
            default_model: None,
            activity_sweeper: true,
            file_retention: crate::file_retention::FileRetentionSettings::default(),
            tool_output_limits: crate::tool_output::Limits::default(),
            file_watcher: true,
            event_persistence: true,
            code_mode_runtime: None,
            code_mode_timeout: std::time::Duration::from_secs(120),
            plugin_source: None,
            app: AppMetadata::detected(),
        }
    }
}

// ===========================================================================
// Shared registries (the composition root's cross-references)
// ===========================================================================

/// The per-location service registry: the engine's authority for "which
/// locations are assembled". Shared with the per-location ports (the
/// interruptor) and the subagent child-execution adapter, which resolve
/// bundles by location without Arc cycles.
#[derive(Default, Clone)]
struct ServiceRegistry(Arc<DashMap<LocationRef, Arc<LocationServices>>>);

impl ServiceRegistry {
    fn get(&self, location: &LocationRef) -> Option<Arc<LocationServices>> {
        self.0.get(location).map(|entry| Arc::clone(entry.value()))
    }

    /// Incumbent-wins insert, aligned with `LocationServiceMap::adopt`:
    /// an already-registered bundle stays the engine's answer for the
    /// location — a later assembler never displaces it. Returns the
    /// effective bundle and whether the fresh one won the slot.
    fn insert(
        &self,
        location: LocationRef,
        services: Arc<LocationServices>,
    ) -> (Arc<LocationServices>, bool) {
        match self.0.entry(location) {
            dashmap::mapref::entry::Entry::Occupied(existing) => {
                (Arc::clone(existing.get()), false)
            }
            dashmap::mapref::entry::Entry::Vacant(slot) => {
                let effective = Arc::clone(&services);
                slot.insert(services);
                (effective, true)
            }
        }
    }

    fn remove(&self, location: &LocationRef) {
        self.0.remove(location);
    }

    fn locations(&self) -> Vec<LocationRef> {
        self.0.iter().map(|entry| entry.key().clone()).collect()
    }
}

/// Everything the per-location plugin closures need beyond the graph's
/// own state (v2 plugins resolve these from the layer graph).
struct PluginInputs {
    location: LocationRef,
    services: ServiceRegistry,
    hooks: Arc<crate::hooks::HookRegistry>,
    agents: Arc<crate::location::AgentRegistry>,
    tools: Arc<crate::location::ToolRegistryState>,
    tool_services: Arc<ToolServices>,
    permission: Permission,
    forms: Forms,
    shell: Shell,
    jobs: Arc<Jobs>,
    session_env: Arc<crate::env::SessionEnv>,
    mcp: McpRegistry,
    skills: Arc<skills::ConfigSkillTable>,
    subagents: Arc<SubagentJob>,
    catalog: Arc<Catalog>,
    config_documents: Arc<Vec<oc_schema::config::Document>>,
    home: PathBuf,
    /// Project resolution for runtime destinations (`session_move`).
    projects: Arc<dyn crate::project::ProjectStore>,
    /// The id generator (move inbox admission ids).
    ids: Arc<dyn IdGen>,
    /// This location's websearch service (v2 `WebSearch.Service`): the
    /// env-key-eligible providers + the config-seeded default selection.
    websearch: Arc<crate::tool::websearch::WebSearch>,
    /// G-82 — this location's progress recorder (shared with the runner).
    progress_log: crate::session::runner::publisher::ProgressLog,
}

impl PluginInputs {
    /// The shell service handle the shell tool executes against.
    fn shell_for_tools(&self) -> Shell {
        self.shell.clone()
    }

    fn services(&self) -> ServiceRegistry {
        self.services.clone()
    }

    fn location(&self) -> LocationRef {
        self.location.clone()
    }
}

// ===========================================================================
// The engine
// ===========================================================================

/// The composition root. Clone-disallowed by design; share through `Arc`
/// if a caller needs to.
pub struct Engine {
    pub data_root: PathBuf,
    pub home: PathBuf,
    pub db: Arc<Database>,
    pub bus: Arc<Bus>,
    pub catalog: Arc<Catalog>,
    /// The live models-dev catalog service (v2 `ModelsDev.Service`): the
    /// boot [`Engine::catalog`] is its snapshot; `get()` serves refreshes
    /// (the server's model surface reads it live).
    pub catalog_service: Arc<crate::provider_catalog::refresh::CatalogService>,
    /// The integration/auth host (BE-3): auth-method registry, credential
    /// connections, OAuth/command attempt lifecycle, token refresh.
    pub integration: Arc<crate::integration::IntegrationHost>,
    /// G-167 — the live copilot `/models` sync: the merged dynamic
    /// github-copilot snapshot behind resolution + the free-title hook.
    pub copilot_sync: Arc<crate::provider_catalog::copilot_sync::CopilotSync>,
    /// G-209 — the live Modal `/models` sync: the derived dynamic
    /// modal snapshot behind resolution.
    pub modal_sync: Arc<crate::provider_catalog::modal_sync::ModalSync>,
    /// G-259 — the azure deployment discovery sync: the narrowed
    /// azure snapshot behind resolution (only deployed models).
    pub azure_sync: Arc<crate::provider_catalog::azure_sync::AzureSync>,
    /// G-259 — the DigitalOcean routers sync: the merged `router:*`
    /// snapshot behind resolution.
    pub digitalocean_sync: Arc<crate::provider_catalog::digitalocean_sync::DigitalOceanSync>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGen>,
    rng: Arc<dyn RngSource>,
    llm: Arc<dyn LlmClient>,
    resolver: Arc<dyn ModelResolver>,
    /// The shared transport every per-location provider overlay binds
    /// onto (the engine resolver and each location overlay share one).
    facade_transport: SharedTransport,
    /// The project store (v2 `Project.Service` persistence): resolve /
    /// activate / update over the shared database.
    pub projects: Arc<crate::project::SqliteProjectStore>,
    /// AUD-03: the project reference registry (v2 `Reference.Service`) —
    /// named local/git sources over the global repos cache.
    pub references: Arc<crate::reference::ReferenceService>,
    reference_sweeper: Option<tokio::task::JoinHandle<()>>,
    tool_output: Arc<ToolOutput>,
    /// The v2 location service map (graph lifecycle authority: adopt /
    /// invalidate / reload + the TTL sweeper).
    pub locations: Arc<LocationServiceMap>,
    services: ServiceRegistry,
    inputs: Arc<DashMap<LocationRef, Arc<PluginInputs>>>,
    /// Per-location shutdown signals for the background tasks an
    /// assemble spawns (the MCP summary-cache refresh loop and the MCP
    /// reconcile); `invalidate` rings them so a superseded bundle's
    /// loops stop instead of leaking for the process lifetime.
    location_shutdown: Arc<DashMap<LocationRef, tokio::sync::watch::Sender<bool>>>,
    /// G-364 — locations whose graph ran the shutdown sequence
    /// (`LocationLifecycle.shutdown` closed their rpc domain). A later
    /// re-assembly clears the mark (a fresh location gets a fresh Rpc
    /// node, `makeLocationNode`).
    shutdown_marks: Arc<DashMap<LocationRef, ()>>,
    /// Per-location assembly locks: concurrent cold `location()` misses
    /// for the same location produce ONE bundle — both callers receive
    /// it. Entries stay for the engine's lifetime: removing one under
    /// waiters would fork the lock and re-open the double-assembly race.
    assembly_locks: Arc<DashMap<LocationRef, Arc<tokio::sync::Mutex<()>>>>,
    generation: Arc<AtomicU64>,
    sweeper: Option<tokio::task::JoinHandle<()>>,
    /// Bus auto-touch for location activity (RW-12): durable session
    /// events re-arm the emitting location's TTL entry. Dropped (detached)
    /// with the engine.
    activity_touch: Option<crate::bus::ListenGuard>,
    /// The general file-watcher service (v2 `Watcher`): feeds the
    /// per-location location watchers; `disabled()` when the engine boots
    /// with `file_watcher: false`.
    file_watcher: Arc<crate::filesystem::watcher::FileWatcher>,
    /// The shared location-watcher ignore policy (v2
    /// `LocationWatcherPolicy` — `watcher.ignore` config entries).
    watcher_policy: Arc<crate::filesystem::location_watcher::LocationWatcherPolicy>,
    /// Per-location location watchers (v2 `LocationWatcher` nodes),
    /// stopped on invalidate (no leaked watches/tasks).
    location_watchers:
        Arc<DashMap<LocationRef, crate::filesystem::location_watcher::LocationWatcherHandle>>,
    /// RA-04 retention sweeps (tool-output + shell); aborted in `shutdown`.
    cleanup_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// The Code Mode interpreter seam (drives the per-location `execute`
    /// registration in `assemble`); `None` keeps the flat tool surface.
    code_mode_runtime: Option<Arc<dyn crate::tool::codemode::CodeModeRuntime>>,
    code_mode_timeout: std::time::Duration,
    /// The plugin registration source (the wave-12 seam): applied at
    /// every location's assembly.
    plugin_source: Option<Arc<dyn crate::plugin_apply::LocationPluginSource>>,
    /// The app identity for the request User-Agent (options.app).
    app: AppMetadata,
    /// RF-01 — the running local-provider inventory (ollama/lmstudio/
    /// vllm runtime discovery): shared by the engine resolver and every
    /// per-location overlay; the server's refresh loop keeps it fresh.
    pub local: Arc<crate::provider_catalog::local::LocalDiscovery>,
}

impl Engine {
    /// Boots the engine: database + migrations, durable bus with
    /// projectors, catalog, global ports, and the location map.
    pub async fn boot(options: EngineOptions) -> Engine {
        std::fs::create_dir_all(&options.data_root).expect("data root");
        // P10-DB1: the engine's database path goes through the channel
        // scheme (`database::path`, the port of v2's `databasePath`) —
        // NOT a hard-pinned `opencode.db`. The channel comes from the
        // one workspace source (`oc_util::channel::current`), so the
        // engine, `oc-cli serve`, and a channel-matched v2 build all
        // resolve the SAME file (e.g. `OPENCODE_CHANNEL=stable` opens
        // `opencode-stable.db` like the pinned reference build).
        let db = Arc::new(
            Database::open_location(
                crate::database::engine_location(&options.data_root),
                // G-445 concern②/W13: the engine's boot is the
                // PRODUCTION migration path — it must carry the data
                // root so the fresh-install bootstrap imports a
                // pre-existing legacy `auth.json` (the default
                // options' empty `global_data` silently skipped the
                // import; the ref's `Global.data` rides the layer).
                crate::database::MigrationOptions { global_data: Some(options.data_root.clone()) },
            )
            .await
            .expect("database"),
        );
        let bus = Arc::new(Bus::new(
            (*db).clone(),
            BusOptions {
                clock: options.clock.clone(),
                ids: options.ids.clone(),
                persist: options.event_persistence,
                ..BusOptions::deterministic()
            },
        ));
        install_projectors(&bus);
        // The models-dev catalog service (v2 `ModelsDev` layer): the KV
        // cache populates the boot catalog when present (v2 populate:
        // cache → snapshot), and the boot-spawned spaced loop keeps it
        // fresh (models-dev.ts:431-433) when `catalog_fetch` is on. The
        // engine's `catalog` is the boot snapshot of this service — the
        // server's model surface reads the service live.
        let catalog_service = Arc::new(
            crate::provider_catalog::refresh::CatalogService::new(
                Arc::new(crate::provider_catalog::refresh::ReqwestCatalogSource::new(
                    options.catalog_url.clone().unwrap_or_else(|| {
                        crate::provider_catalog::refresh::DEFAULT_SOURCE.to_string()
                    }),
                    crate::session::runner::model_request::useragent(&options.app),
                )),
                Arc::new(crate::provider_catalog::refresh::DbCatalogKv::new((*db).clone())),
                options.clock.clone(),
            )
            .with_bus((*bus).clone()),
        );
        if !catalog_service.populate_from_cache().await {
            catalog_service.adopt((*options.catalog).clone());
        }
        let catalog = catalog_service.get();
        if options.catalog_fetch {
            let refresh_loop = Arc::clone(&catalog_service);
            tokio::spawn(async move {
                // v2: `refresh().pipe(Effect.repeat(Schedule.spaced(ttl)),
                // Effect.ignore)` — an immediate pass, then one every
                // 5 minutes; failures are logged and ignored (the catalog
                // stays on its frozen snapshot while offline).
                loop {
                    if let Err(error) = refresh_loop.refresh(false).await {
                        // v2 logs and ignores (`tapCause(logError) + ignore`).
                        // G-387: the shared logging gate (file always,
                        // stderr under OPENCODE_PRINT_LOGS=1).
                        oc_util::logging::log(
                            oc_util::logging::Level::Warn,
                            &format!("[models-dev] Failed to fetch models.dev: {error}"),
                        );
                    }
                    tokio::time::sleep(crate::provider_catalog::refresh::REFRESH_TTL).await;
                }
            });
        }
        let tool_output = Arc::new(ToolOutput::new(&options.data_root, options.clock.clone()));
        // G-33 — the config `tool_output.max_lines/max_bytes` keys were
        // parsed but never consumed; the boot applies them to the shared
        // service (`Editor.configure`, tool-output.ts) so every truncate
        // call honors the configured budget.
        tool_output.configure(options.tool_output_limits);
        // RA-04 (tool-output.ts:129-144 / shell.ts:104-109): the two
        // hourly retention sweeps — spilled tool output and shell capture
        // files — run for the engine lifetime. Handles are retained and
        // aborted in `shutdown` (v2 scopes these fibers to the layer).
        let tool_output_cleanup = crate::tool_output::spawn_cleanup_task(
            Arc::clone(&tool_output),
            Some(options.file_retention.cleanup_interval),
        );
        let shell_cleanup = crate::shell::spawn_cleanup_task(
            options.data_root.clone(),
            Arc::clone(&options.clock),
            Some(options.file_retention.cleanup_interval),
        );
        let projects = Arc::new(crate::project::SqliteProjectStore::new((*db).clone()));
        let llm: Arc<dyn LlmClient> =
            options.llm.clone().unwrap_or_else(|| Arc::new(RouteLlmClient));
        // One shared transport: the engine-level resolver and every
        // per-location provider overlay bind onto it.
        let facade_transport: SharedTransport =
            Arc::new(oc_ai::route::transport::reqwest_transport::ReqwestTransport::new());
        // The integration/auth host (BE-3): registry over the catalog's
        // key/env surface + the named OAuth providers; credential rows +
        // events ride the engine's database and bus.
        let integration = crate::integration::IntegrationHost::new(
            Arc::clone(&db),
            Arc::clone(&bus),
            &catalog,
            &crate::session::runner::model_request::useragent(&options.app),
        );
        // G-167 — the live copilot `/models` sync (the ref plugin's
        // `load()` + provider transform): shared by the resolver (the
        // merged dynamic model surface) and the free-title hook.
        //
        // The boot-time refresh spawns ONLY when a stored github-copilot
        // credential binding exists, and its first action is a yield:
        // an unconditional mid-boot spawn gave the runtime an extra
        // scheduling point that let the boot-spawned models-dev refresh
        // loop's `models-dev.refreshed` publish race ahead of boot's
        // tail under parallel load (the workspace-merge gate
        // regression). Plain boots and tests (no stored binding) spawn
        // nothing at all and the static catalog serves github-copilot.
        let copilot_sync = Arc::new(crate::provider_catalog::copilot_sync::CopilotSync::new(
            Arc::clone(&facade_transport),
        ));
        if let Some(binding) = integration.credential_bindings().get("github-copilot") {
            let copilot_sync = Arc::clone(&copilot_sync);
            let catalog = Arc::clone(&catalog);
            let useragent = crate::session::runner::model_request::useragent(&options.app);
            tokio::spawn(async move {
                // Stay out of boot's critical section: the ref forks its
                // load at plugin init, but a short deferral only shifts
                // the sync — it never blocks boot or competes with the
                // models-dev loop's first tick.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let base_url = binding.base_url.clone().unwrap_or_else(|| {
                    crate::provider_catalog::copilot_sync::COPILOT_BASE_URL_FALLBACK.to_string()
                });
                copilot_sync.refresh(&catalog, base_url, binding.api_key, useragent).await;
            });
        }
        // G-209 — the live Modal `/models` sync (the ref plugin's
        // `load()` + provider transform): spawned ONLY when a Modal
        // API key exists (credential binding or MODAL_PROXY_TOKEN);
        // no key → inert, the static modal catalog serves unchanged.
        let modal_sync = Arc::new(crate::provider_catalog::modal_sync::ModalSync::new(Arc::clone(
            &facade_transport,
        )));
        if let Some(api_key) = integration
            .credential_bindings()
            .get(crate::provider_catalog::modal_sync::MODAL_PROVIDER_ID)
            .map(|binding| binding.api_key)
            .or_else(|| {
                std::env::var(crate::provider_catalog::modal_sync::MODAL_PROXY_TOKEN_ENV)
                    .ok()
                    .filter(|value| !value.is_empty())
            })
        {
            // modal.ts:32 — the base URL comes from the provider's
            // settings (the catalog record's `api` default unless the
            // config overlay replaced it).
            let base_url = catalog
                .provider(crate::provider_catalog::modal_sync::MODAL_PROVIDER_ID)
                .and_then(|snapshot| snapshot.info.settings.as_ref())
                .and_then(|settings| settings.rest.get("baseURL"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
            match base_url {
                Some(base_url) => {
                    let modal_sync = Arc::clone(&modal_sync);
                    let catalog = Arc::clone(&catalog);
                    tokio::spawn(async move {
                        // Stay out of boot's critical section (same
                        // deferral discipline as the copilot sync).
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        modal_sync.refresh(&catalog, base_url, api_key).await;
                    });
                }
                None => modal_sync.clear(),
            }
        } else {
            modal_sync.clear();
        }
        // G-259 — the azure deployment discovery sync (the ref plugin's
        // `discover` + model transform, azure.ts:289-411): spawned ONLY
        // when a drivable azure credential resolves (stored key /
        // azure-cli OAuth / env key connection) AND no custom baseURL
        // is configured (a gateway endpoint may expose other
        // deployments than the resource does, so it keeps the catalog,
        // azure.ts:293-297); no credential → inert, the static catalog
        // serves unchanged.
        let azure_sync = Arc::new(crate::provider_catalog::azure_sync::AzureSync::new(Arc::clone(
            &facade_transport,
        )));
        let azure_custom_base = options
            .connections
            .get(crate::provider_catalog::azure_sync::AZURE_PROVIDER_ID)
            .and_then(|connection| connection.base_url.clone())
            .or_else(|| {
                options
                    .custom_providers
                    .iter()
                    .find(|custom| {
                        custom.id == crate::provider_catalog::azure_sync::AZURE_PROVIDER_ID
                            && !custom.base_url.is_empty()
                    })
                    .map(|custom| custom.base_url.clone())
            });
        if azure_custom_base.is_none() {
            let azure_sync = Arc::clone(&azure_sync);
            let catalog = Arc::clone(&catalog);
            let integration = Arc::clone(&integration);
            let useragent = crate::session::runner::model_request::useragent(&options.app);
            tokio::spawn(async move {
                // Stay out of boot's critical section (same deferral
                // discipline as the copilot/modal syncs).
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if let Some(input) =
                    crate::provider_catalog::azure_sync::resolve_azure_discovery_input(&integration)
                        .await
                {
                    azure_sync
                        .refresh(
                            &catalog,
                            &crate::provider_catalog::azure_sync::AzureEndpoints::default(),
                            input.resource,
                            input.auth,
                            &useragent,
                        )
                        .await;
                }
            });
        }
        // G-259 — the DigitalOcean routers sync (the ref plugin's
        // `load` + provider transform + its 5-minute repeat,
        // digitalocean.ts:171-178): the repeat loop runs ONLY when a
        // DigitalOcean credential is stored — the copilot/modal spawn
        // discipline ("plain boots and tests spawn nothing"). The
        // credential pre-check runs INSIDE the deferred task (never an
        // extra await in boot's critical section — an added boot yield
        // lets the boot-spawned models-dev refresh publish race ahead
        // of boot's tail, the workspace-merge regression the copilot
        // spawn's 1s deferral guards); the loop itself re-resolves per
        // tick, so a removed or type-changed credential still clears
        // on the schedule.
        let digitalocean_sync =
            Arc::new(crate::provider_catalog::digitalocean_sync::DigitalOceanSync::new(
                Arc::clone(&facade_transport),
            ));
        {
            let digitalocean_sync = Arc::clone(&digitalocean_sync);
            let catalog = Arc::clone(&catalog);
            let integration = Arc::clone(&integration);
            let useragent = crate::session::runner::model_request::useragent(&options.app);
            tokio::spawn(async move {
                // Stay out of boot's critical section, then repeat on
                // the ref's 5-minute schedule.
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let has_credential = integration
                    .store()
                    .list(crate::provider_catalog::digitalocean_sync::DIGITALOCEAN_PROVIDER_ID)
                    .await
                    .map(|rows| !rows.is_empty())
                    .unwrap_or(false);
                if !has_credential {
                    return; // no credential — the sync stays inert
                }
                loop {
                    match crate::provider_catalog::digitalocean_sync::resolve_digitalocean_credential(
                        &integration,
                    )
                    .await
                    {
                        Some((access, expires)) => {
                            digitalocean_sync
                                .refresh(
                                    &catalog,
                                    crate::provider_catalog::digitalocean_sync::DIGITALOCEAN_ROUTERS_ENDPOINT,
                                    access,
                                    expires,
                                    &useragent,
                                )
                                .await;
                        }
                        None => digitalocean_sync.clear(),
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                }
            });
        }
        // CRED-A1: keep the TYPED resolver handle when we own it — the        // `models-dev.refreshed` subscription swaps its catalog cell so
        // refreshes propagate to resolution without a re-boot (v2
        // re-reads `ModelsDev.get()` on every Refreshed event and
        // reloads integrations + providers, models-dev.ts:61-66).
        let mut catalog_resolver: Option<Arc<resolver::CatalogModelResolver>> = None;
        // RF-01 — the shared local-provider discovery snapshot
        // (ollama/lmstudio/vllm runtime inventory): empty at boot; the
        // server composition root's refresh loop populates it and the
        // resolvers read it live (never blocks boot, ref local.ts:116).
        let local = Arc::new(crate::provider_catalog::local::LocalDiscovery::new());
        let resolver: Arc<dyn ModelResolver> =
            options.model_resolver.clone().unwrap_or_else(|| {
                let typed = Arc::new(
                    resolver::CatalogModelResolver::new(
                        FacadeContext::new(Arc::clone(&facade_transport))
                            .with_integrations(Arc::clone(&integration)),
                        Arc::clone(&catalog),
                        options.connections.clone(),
                        options.custom_providers.clone(),
                        options.default_model.clone(),
                    )
                    .with_credentials(Arc::clone(&integration.credential_bindings()))
                    .with_console(Arc::clone(&integration.console_providers()))
                    .with_local(Arc::clone(&local))
                    .with_copilot_sync(Arc::clone(&copilot_sync))
                    .with_modal_sync(Arc::clone(&modal_sync))
                    .with_azure_sync(Arc::clone(&azure_sync))
                    .with_digitalocean_sync(Arc::clone(&digitalocean_sync))
                    // G-363 — the leaf resolver falls back to the first
                    // available text model when no pin and no default
                    // exist (model-resolver.ts:402-417).
                    .with_first_available_fallback(),
                );
                catalog_resolver = Some(Arc::clone(&typed));
                typed
            });

        // Credential-driven provider bindings (copilot transport): the
        // boot snapshot + a refresh loop on credential/integration events
        // (v2 re-resolves per attempt; the snapshot keeps bind()
        // synchronous).
        integration.refresh_provider_bindings().await;
        integration.refresh_console().await;
        integration.refresh_wellknown_documents().await;
        {
            use futures::StreamExt as _;
            let host = Arc::clone(&integration);
            let mut subscription = bus.subscribe_types(&[
                crate::bus::registry::CREDENTIAL_SWITCHED,
                crate::bus::registry::CREDENTIAL_UPDATED,
                crate::bus::registry::INTEGRATION_UPDATED,
            ]);
            tokio::spawn(async move {
                // Well-known manifests also refresh on a 10-minute
                // interval (config.ts:303-317).
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(600));
                loop {
                    tokio::select! {
                        event = subscription.next() => {
                            if event.is_none() {
                                break;
                            }
                        }
                        _ = interval.tick() => {}
                    }
                    host.refresh_provider_bindings().await;
                    host.refresh_console().await;
                    host.refresh_wellknown_documents().await;
                }
            });
        }
        // CRED-A1 catalog-refresh propagation (v2 models-dev.ts:61-66:
        // on `ModelsDev.Event.Refreshed`, re-read the live service and
        // reload the integration + provider registries): the resolver's
        // shared catalog cell swaps to the fetched snapshot and the
        // integration host re-installs the catalog key/env methods, so a
        // refresh mid-session needs no re-boot.
        if let Some(typed) = catalog_resolver {
            use futures::StreamExt as _;
            let mut subscription =
                bus.subscribe_types(&[crate::bus::registry::MODELS_DEV_REFRESHED]);
            let service = Arc::clone(&catalog_service);
            let host = Arc::clone(&integration);
            let listener = Arc::clone(&typed);
            tokio::spawn(async move {
                while subscription.next().await.is_some() {
                    let next = service.get();
                    listener.refresh_catalog(Arc::clone(&next));
                    host.reload_catalog(&next);
                }
            });
            // v2 plugin/models-dev.ts:69-73 — a refresh that landed between
            // the boot snapshot (`catalog` above) and the subscription just
            // created published `models-dev.refreshed` to nobody here: the
            // event is ephemeral (bus/registry.rs:423), and a later loop
            // pass neither fetches inside the TTL nor publishes an
            // unchanged digest (refresh.rs:230-242), so a lost first event
            // would leave the resolver on the boot snapshot for the life
            // of the process (G-801). On a cold cache that snapshot read
            // served the bundled catalog, so re-read the live service once
            // now and apply it when it differs from the resolver's
            // catalog — the ref's own catch-up shape.
            let latest = catalog_service.get();
            if !Arc::ptr_eq(&latest, &typed.catalog()) {
                typed.refresh_catalog(Arc::clone(&latest));
                integration.reload_catalog(&latest);
            }
        }
        // The boot globals carry the engine-level ports; per-location
        // globals (built in `assemble`) swap in the location's plugin
        // supervisor and per-location close ports.
        let services = ServiceRegistry::default();
        let interruptor = Arc::new(EngineInterruptor { services: services.clone() });
        let config_cache = Arc::new(EngineConfigCache { generation: Arc::new(AtomicU64::new(1)) });
        let globals = GlobalServices::new(
            Arc::clone(&db),
            Arc::clone(&bus),
            Arc::clone(&projects) as Arc<dyn crate::project::ProjectStore>,
            Arc::clone(&catalog),
            options.clock.clone(),
            options.home.clone(),
            interruptor,
            config_cache,
            Arc::new(EngineLevelPermissionPort),
            Arc::new(EngineLevelFormsPort),
            PluginSupervisor::new(),
        );
        let locations = Arc::new(LocationServiceMap::new(Arc::new(globals)));
        // The general file-watcher service (v2 Watcher node, started with
        // the instance) + the shared location-watcher policy. The
        // per-location LocationWatcher spawns at each location assembly.
        let file_watcher = if options.file_watcher {
            crate::filesystem::watcher::FileWatcher::new()
        } else {
            crate::filesystem::watcher::FileWatcher::disabled()
        };
        let watcher_policy = crate::filesystem::location_watcher::LocationWatcherPolicy::new();
        // AUD-03: the global reference registry (reference.ts) over the
        // global repos cache root, with the hourly refresh sweep
        // (reference.ts:111-112).
        let references = Arc::new(crate::reference::ReferenceService::new(
            &oc_util::global_roots::resolve().repos(),
            Arc::clone(&options.clock),
        ));
        // F-5: the reference registry notify leg publishes
        // `reference.updated` on every mutation (reference.ts:104-108).
        references.set_bus(Arc::clone(&bus));
        let reference_sweeper = match tokio::runtime::Handle::try_current() {
            Ok(handle) => Some(handle.spawn({
                let references = Arc::clone(&references);
                async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                        references.refresh_all();
                    }
                }
            })),
            Err(_) => None,
        };
        let touch_bus: Bus = (*bus).clone();
        let engine = Engine {
            data_root: options.data_root.clone(),
            home: options.home.clone(),
            db,
            bus,
            catalog,
            catalog_service,
            integration,
            copilot_sync,
            modal_sync,
            azure_sync,
            digitalocean_sync,
            clock: options.clock.clone(),
            ids: options.ids.clone(),
            rng: options.rng.clone(),
            llm,
            resolver,
            facade_transport,
            projects,
            references,
            reference_sweeper,
            tool_output,
            locations: Arc::clone(&locations),
            services,
            inputs: Arc::new(DashMap::new()),
            location_shutdown: Arc::new(DashMap::new()),
            shutdown_marks: Arc::new(DashMap::new()),
            assembly_locks: Arc::new(DashMap::new()),
            generation: Arc::new(AtomicU64::new(1)),
            sweeper: options.activity_sweeper.then(|| {
                crate::location_services::spawn_activity_sweeper(
                    crate::location_services::SweeperConfig::default(),
                    Arc::clone(&locations),
                    Arc::clone(&locations.globals().activity),
                )
            }),
            activity_touch: options.activity_sweeper.then(|| {
                crate::location_services::attach_activity_bus_touch(
                    &touch_bus,
                    Arc::clone(&locations),
                    Arc::clone(&locations.globals().activity),
                )
            }),
            file_watcher,
            watcher_policy,
            location_watchers: Arc::new(DashMap::new()),
            cleanup_tasks: vec![tool_output_cleanup, shell_cleanup],
            code_mode_runtime: options.code_mode_runtime.clone(),
            code_mode_timeout: options.code_mode_timeout,
            plugin_source: options.plugin_source.clone(),
            app: options.app,
            local,
        };
        // DB-D2 (location-lifecycle.ts:36-45): every durable session
        // event re-activates its location's project (`Project.activate`,
        // 60 s rate-limited inside the store). v2 forks the activate off
        // the listener so the write never blocks publish — the spawn
        // mirrors that. Registered once at the engine level: per-location
        // listeners would each activate their own project id, and the
        // rate limiter dedupes exactly like v2's `activated` map.
        {
            let projects = Arc::clone(&engine.projects);
            let services = engine.services.clone();
            let handle = tokio::runtime::Handle::current();
            let listener: crate::bus::Listener = {
                let bus = (*engine.bus).clone();
                Arc::new(move |event| {
                    if event.durable.is_none() || !event.type_.starts_with("session.") {
                        return Ok(());
                    }
                    let Some(location) = event.location.clone() else {
                        return Ok(());
                    };
                    let Some(services) = services.get(&LocationRef::from(&location)) else {
                        return Ok(());
                    };
                    let project_id = services.project.id.clone();
                    let bus = bus.clone();
                    let projects = Arc::clone(&projects);
                    handle.spawn(async move {
                        if let Some(info) = projects.activate(&project_id).await {
                            // Location-stamped publish (the ref's listener
                            // activates on the location-scoped bus handle —
                            // lifecycle.ts:37-45).
                            if let Some(definition) =
                                crate::bus::registry::by_type(crate::bus::registry::PROJECT_UPDATED)
                            {
                                let options = crate::bus::PublishOptions {
                                    location: Some(location),
                                    ..Default::default()
                                };
                                let _ = bus.publish(definition, info.to_json(), options).await;
                            }
                        }
                    });
                    Ok(())
                })
            };
            engine.bus.listen(listener).detach();
        }
        // DB-D12 (v1-migration layer — forkScoped at boot): move legacy v1
        // content (`session`/`message`/`part`) into `session_v2` /
        // `session_message` in the background. Fresh v2 databases have no
        // legacy `session` table and complete immediately; the KV state
        // machine (`migration.v1-v2`) makes reruns resume or no-op.
        {
            let db = Arc::clone(&engine.db);
            let data_root = engine.data_root.clone();
            tokio::spawn(async move {
                let _ = crate::database::v1_migration::run(
                    &db,
                    crate::database::v1_migration::RunOptions {
                        data_root: Some(data_root),
                        ..Default::default()
                    },
                )
                .await;
            });
        }
        engine
    }

    /// The assembled per-location bundle (building on first use).
    pub async fn location(
        &self,
        location: LocationRef,
    ) -> Result<Arc<LocationServices>, BootError> {
        if let Some(existing) = self.services.get(&location) {
            return Ok(existing);
        }
        // Cold path — one assembler per location: the per-location lock
        // serializes concurrent misses, and the lock holder re-checks
        // the registry so every waiter receives the SAME bundle.
        let lock = Arc::clone(
            self.assembly_locks
                .entry(location.clone())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                .value(),
        );
        let _guard = lock.lock().await;
        if let Some(existing) = self.services.get(&location) {
            return Ok(existing);
        }
        let services = self.assemble(&location).await?;
        // G-364 — a fresh assembly is a fresh location lifecycle (and a
        // fresh Rpc node); the previous shutdown mark no longer applies.
        self.shutdown_marks.remove(&location);
        Ok(services)
    }

    /// Invalidates a location: graph shutdown sequence (per-location
    /// permission close → forms close → rpc close → `location.shutdown`)
    /// + service teardown.
    pub async fn invalidate(&self, location: &LocationRef) {
        self.services.remove(location);
        self.inputs.remove(location);
        // G-364 — the graph's shutdown sealed the location's rpc domain;
        // remember the mark so `/api/rpc` keeps answering
        // `rpc.unavailable` (rpc.ts:105-107) even though the registry
        // entry is gone. A later `location()` re-assembly clears it.
        self.shutdown_marks.insert(location.clone(), ());
        // Stop the bundle's background tasks (the MCP summary-cache
        // refresh loop and the in-flight reconcile) — without this every
        // invalidate leaks one poll loop holding the superseded registry.
        if let Some((_, shutdown)) = self.location_shutdown.remove(location) {
            let _ = shutdown.send(true);
        }
        // Stop the location watcher (v2 layer finalizer): tearing the task
        // down drops its watch subscription, so no native watch leaks.
        if let Some((_, mut watcher)) = self.location_watchers.remove(location) {
            watcher.stop().await;
        }
        self.locations.invalidate(location).await;
    }

    /// Every live location.
    #[must_use]
    pub fn live_locations(&self) -> Vec<LocationRef> {
        self.services.locations()
    }

    /// G-364 — whether the location's rpc domain accepts calls: false
    /// once the location's graph ran the shutdown sequence
    /// (`rpc.close` resolved the `closed` Deferred — `call` answers
    /// `rpc.unavailable`, rpc.ts:105-107) and before a re-assembly.
    /// Locations never assembled (no mark) are open.
    #[must_use]
    pub fn location_rpc_available(&self, location: &LocationRef) -> bool {
        !self.shutdown_marks.contains_key(location)
    }

    /// G-48 — hot re-apply of the config `tool_output` budget on a
    /// config reload (v2 ConfigEntryObserver, config/plugin/tool-output
    /// .ts): swaps the shared service's limits; locations invalidated
    /// after this re-assemble their `Shell` captures under the new
    /// budget (assembly reads `ToolOutput::current_limits` live).
    pub fn reload_tool_output_limits(&self, limits: crate::tool_output::Limits) {
        self.tool_output.configure(limits);
    }

    /// Whether a location watcher is running for the location (RV-G2).
    #[must_use]
    pub fn has_location_watcher(&self, location: &LocationRef) -> bool {
        self.location_watchers.contains_key(location)
    }

    /// Shuts the engine down: every location's shutdown sequence, then
    /// the sweeper.
    pub async fn shutdown(&self) {
        for location in self.live_locations() {
            self.invalidate(&location).await;
        }
        if let Some(sweeper) = &self.sweeper {
            sweeper.abort();
        }
        if let Some(reference_sweeper) = &self.reference_sweeper {
            reference_sweeper.abort();
        }
        // The bus auto-touch detaches with the engine (ListenGuard drop).
        let _ = &self.activity_touch;
        for task in &self.cleanup_tasks {
            task.abort();
        }
    }

    // -------------------------------------------------------------------
    // Per-location assembly
    // -------------------------------------------------------------------

    async fn assemble(&self, location: &LocationRef) -> Result<Arc<LocationServices>, BootError> {
        // Project identity: worktree + project id. DB-D3: resolution
        // publishes onto the engine bus (`worktree.resolved` durable
        // facts + `project.updated`), not into the void — the session
        // projector re-owns adopted sessions off those events.
        let project_events = Arc::new(crate::project::BusProjectEvents::new((*self.bus).clone()));
        let project_resolver = crate::project::Resolver::new(
            Arc::clone(&self.projects) as Arc<dyn crate::project::ProjectStore>,
            Arc::clone(&project_events) as Arc<dyn crate::project::ProjectEvents>,
        );
        let project = project_resolver.resolve(location.as_path()).await;
        // DB-D2 (location-lifecycle.ts:34): activating the location's
        // project records activity for recency ordering — the WRITE only.
        // The wire frame (`project.updated`, location-stamped) is owned by
        // the server announce module (the location-start announcement the
        // m1 goldens pin); a second unstamped publish here would duplicate
        // it, so assemble never publishes.
        let _ = self.projects.activate(&project.id).await;
        let worktree = project.canonical.clone();

        // The config snapshot for this location. `OPENCODE_CONFIG` (the
        // explicit file source, v2 `Config.file`) applies to every load —
        // the boot-time provider seeding and the location config must see
        // the same document.
        let global_dirs = GlobalDirs {
            // The shared v2 global config dir (`.config/opencode`) — the
            // boot seeding, the config endpoint and this per-location
            // load must read the SAME documents (dogfood2 bug 3: the
            // suffixed dir hid config providers from the resolver).
            config: self.home.join(".config").join("opencode"),
            home: self.home.clone(),
        };
        let loaded = Loader::new(location.as_path().to_path_buf(), global_dirs)
            .with_wellknown(Arc::new(
                crate::integration::wellknown_config::HostWellknownSource::new(Arc::clone(
                    self.integration.wellknown_documents(),
                )),
            ))
            .load();

        // Per-location provider overlay (v2 resolves providers per
        // location — `provider.ts` reads the layer's `Config`): custom
        // providers + the model default from THIS location's config,
        // consulted before the engine-level (boot/global) bindings. A
        // daemon booted in one directory thereby serves every project's
        // config-seeded providers.
        let mut location_providers = providers_from_config(&loaded);
        // G-64: the plugin host's `ctx.provider.transform` table folds
        // into THIS location's overlay before the resolver binds (the
        // same v2 activation order — plugins after config); the
        // `ctx.reference.transform` sources land in the engine's
        // ReferenceService.
        if let Some(source) = &self.plugin_source {
            let provider_defs = source.provider_defs();
            if !provider_defs.is_empty() {
                crate::plugin_apply::apply_plugin_providers(
                    &mut location_providers,
                    &provider_defs,
                );
            }
            let reference_defs = source.reference_defs();
            if !reference_defs.is_empty() {
                crate::plugin_apply::apply_plugin_references(&self.references, &reference_defs);
            }
        }
        // G-270② — the per-location reference table (ref's Reference node
        // is a location node, reference.ts:124-128): seeded from the
        // engine's plugin-applied sources, then this location's config
        // documents apply through ONE transform (the config plugin's
        // `ctx.reference.transform`, config/plugin/reference.ts:23-52) —
        // which forks the materialization refresh and publishes
        // `reference.updated` exactly like a ref location boot.
        let references = {
            let service = Arc::new(crate::reference::ReferenceService::new(
                &oc_util::global_roots::resolve().repos(),
                Arc::clone(&self.clock),
            ));
            service.set_bus(Arc::clone(&self.bus));
            service.install(self.references.sources());
            let config_sources = crate::reference::ReferenceService::sources_from_config(
                &loaded.entries,
                location.as_path(),
                &self.home,
            );
            if !config_sources.is_empty() {
                service.apply(config_sources);
            }
            service
        };
        let config_documents = Arc::new(crate::config::agent_md::load_documents(&loaded.entries));

        // The managed-policy runtime (CONFIG-C7, config/plugin/policy.ts):
        // the merged statement list — authored documents reversed (the
        // user-global document outranks the repository's) with the
        // connected Console's organization statements last — executes on
        // two surfaces here: `provider.use` deny prunes the location's
        // config provider bindings and refuses model resolution (v2's
        // provider catalog transform removes denied records), and
        // `permission` deny rides the permission engine's evaluate hook
        // (below).
        let policy_managed = Arc::clone(self.integration.console_providers().managed());
        let policy_documents = Arc::clone(&config_documents);
        let policy_list: Arc<
            dyn Fn() -> Vec<crate::config::managed_policy::Statement> + Send + Sync,
        > = Arc::new(move || {
            crate::config::managed_policy::policies(&policy_managed, &policy_documents)
        });
        if !policy_list().is_empty() {
            location_providers.custom.retain(|provider| {
                managed_policy::provider_denied(&policy_list(), &provider.id).is_none()
            });
            if location_providers.default_model.as_ref().is_some_and(|selection| {
                managed_policy::provider_denied(&policy_list(), &selection.provider_id.as_str())
                    .is_some()
            }) {
                location_providers.default_model = None;
            }
        }
        let resolver: Arc<dyn ModelResolver> =
            if crate::provider_catalog::overlay::is_empty(&location_providers) {
                Arc::clone(&self.resolver)
            } else {
                Arc::new(resolver::LocationModelResolver::new(
                    resolver::CatalogModelResolver::new(
                        FacadeContext::new(Arc::clone(&self.facade_transport))
                            .with_integrations(Arc::clone(&self.integration)),
                        // CRED-A1: locations assemble over the LIVE
                        // service catalog — a refresh mid-session feeds
                        // every newly assembled location.
                        self.catalog_service.get(),
                        // CRED-A4: the location's apiKey/baseURL overlays
                        // ride the connection map (catalog-matching ids
                        // keep their native protocol).
                        location_providers.connections.clone(),
                        location_providers.custom,
                        location_providers.default_model,
                    )
                    .with_credentials(Arc::clone(&self.integration.credential_bindings()))
                    .with_console(Arc::clone(&self.integration.console_providers()))
                    .with_local(Arc::clone(&self.local))
                    .with_copilot_sync(Arc::clone(&self.copilot_sync))
                    .with_modal_sync(Arc::clone(&self.modal_sync))
                    .with_azure_sync(Arc::clone(&self.azure_sync))
                    .with_digitalocean_sync(Arc::clone(&self.digitalocean_sync)),
                    Arc::clone(&self.resolver),
                ))
            };
        // The `provider.use` deny surface on resolution: a denied
        // provider never resolves, exactly like a removed catalog
        // record (the catalog-transform equivalent — the engine-level
        // resolver is wrapped only when policies exist).
        let resolver: Arc<dyn ModelResolver> = if policy_list().is_empty() {
            resolver
        } else {
            Arc::new(ManagedPolicyModelResolver {
                inner: resolver,
                policies: Arc::clone(&policy_list),
            })
        };

        // Agents: v2 builtins + config markdown ingestion (seeded by the
        // agent plugin during the graph build over THIS registry).
        let agents = Arc::new(crate::location::AgentRegistry::new());
        let tools = Arc::new(crate::location::ToolRegistryState::new());
        let hooks = Arc::new(crate::hooks::HookRegistry::new());
        // G-167 — the copilot free-title hook (the ref plugin's
        // `session.title` registration, github-copilot.ts:402-432):
        // copilot sessions name themselves through the free gpt-4o-mini
        // utility channel; any failure falls through to the billable
        // title path inside the handler.
        {
            let hook = crate::provider_catalog::copilot_sync::CopilotUtilityTitleHook::new(
                Arc::clone(&self.copilot_sync),
                Arc::clone(&self.facade_transport),
                crate::session::runner::model_request::useragent(&self.app),
            );
            let registration = hooks
                .register_session_title(
                    Arc::new(hook),
                    crate::hooks::HookOptions { provider_id: Some("github-copilot".to_string()) },
                )
                .await;
            hooks.keep(registration);
        }

        // The websearch service (v2 `WebSearch.Service` +
        // `ConfigWebSearchPlugin`): providers eligible through the v2 env
        // connection methods, with the config `websearch` selection as
        // the default (last document owning the key — `Config.latest`).
        let websearch = Arc::new(
            crate::tool::websearch::WebSearch::new(
                (*self.db).clone(),
                // G-224③: the engine's app identity stamps the tavily
                // User-Agent (ref `App.useragent(ctx.app)`).
                crate::tool::websearch_providers::providers_from_env_with_useragent(Some(
                    &crate::session::runner::model_request::useragent(&self.app),
                )),
            )
            .with_config_selection(config_websearch_selection(&config_documents)),
        );

        // Permission engine (session/agent ruleset resolver over the row +
        // the agent table). The single `permission.evaluate` hook point
        // (ref permission.ts:195 `hooks.trigger` — every registered hook
        // mutates the SAME event; last writer wins) composes two writers
        // in ref registration order:
        //
        // 1. the managed-policy deny (CONFIG-C7, ref config/plugin/
        //    policy.ts:54-67 — the config policy plugin registers an
        //    `evaluate` hook that rewrites a matching policy deny onto
        //    the event),
        // 2. the guest plugins' `permission.evaluate` registrations
        //    dispatched through the location's HookRegistry (G-338) —
        //    the returned effect/message WIN (ref evaluates
        //    `event.effect` after the trigger).
        //
        // The rules-deny short-circuit stays AHEAD of both (evaluateInput
        // returns before the hook — a plugin can never un-deny a base
        // deny).
        let permission_policies = Arc::clone(&policy_list);
        let permission_hooks = Arc::clone(&hooks);
        let policy_hook: Option<crate::permission::HookOverride> =
            Some(Arc::new(move |input: crate::permission::HookInput| {
                let policies = permission_policies();
                let hooks = Arc::clone(&permission_hooks);
                Box::pin(async move {
                    // 1. managed policy: a matching deny rewrites the
                    //    computed verdict like the config policy plugin.
                    let mut effect = input.effect;
                    let mut message: Option<String> = None;
                    if let Some(denied) = managed_policy::permission_denied(
                        &policies,
                        &input.action,
                        &input.resources,
                    ) {
                        effect = oc_schema::permission::Effect::Deny;
                        message = Some(denied.message.clone());
                    }
                    // 2. guest plugins: the dispatched event carries the
                    //    (possibly policy-denied) effect; its returned
                    //    effect/message win.
                    let event = crate::hooks::PermissionEvaluateEvent {
                        session_id: input.session_id,
                        agent: input.agent,
                        action: input.action,
                        resources: input.resources,
                        metadata: input.metadata.map(|record| {
                            record
                                .into_iter()
                                .collect::<serde_json::Map<String, serde_json::Value>>()
                        }),
                        source: input.source.and_then(|source| serde_json::to_value(&source).ok()),
                        effect,
                        message: message.clone(),
                    };
                    match hooks.dispatch_permission_evaluate(event).await {
                        Ok(event) => Some(crate::permission::HookVerdict {
                            effect: event.effect,
                            message: event.message,
                        }),
                        // HookOverride has no error channel; a failing
                        // plugin handler keeps the pre-trigger verdict
                        // (fail-open like v2's per-plugin containment).
                        Err(_) => Some(crate::permission::HookVerdict {
                            effect,
                            message: message.clone(),
                        }),
                    }
                })
            }));
        let permission = Permission::new(
            Arc::clone(&self.ids),
            Arc::clone(&self.clock),
            Arc::new(crate::bus::sink::PermissionBusSink::new(
                (*self.bus).clone(),
                Some(schema_location(location)),
            )),
            Arc::new(crate::permission::sql::SqliteSavedGrantStore::new(
                (*self.db).clone(),
                Arc::clone(&self.ids),
                Arc::clone(&self.clock),
            )),
            Arc::new(SessionRuleResolver { db: (*self.db).clone(), agents: Arc::clone(&agents) }),
            oc_schema::id::ProjectId::parse(project.id.clone()),
            policy_hook,
        );

        // Forms + shell + jobs + env.
        let forms = Forms::new(Arc::clone(&self.ids), Arc::clone(&self.clock))
            .with_bus((*self.bus).clone());
        let shell = Shell::new(
            &self.data_root,
            &project.id,
            Arc::clone(&self.ids),
            Arc::clone(&self.clock),
        )
        .with_bus((*self.bus).clone())
        // The `shell.create.before` production dispatch target + the
        // config `shell` key (ShellSelect "config" priority).
        .with_hooks(Arc::clone(&hooks))
        // G-33 — the capture truncation budget (config `tool_output`):
        // read LIVE from the shared service so a G-48 hot re-apply
        // (`reload_tool_output_limits`) reaches locations assembled
        // after the reload.
        .with_output_limits(self.tool_output.current_limits())
        .with_config_shell(config_shell_of(&config_documents));
        let jobs =
            Arc::new(Jobs::new((*self.db).clone(), Arc::clone(&self.ids), Arc::clone(&self.clock)));
        let session_env = Arc::new(crate::env::SessionEnv::new());

        // MCP registry (config-sourced) — server connections reconcile
        // asynchronously at boot like v2. The location's forms service
        // answers elicitations (index.ts:439-446 passes the layer's
        // handler into every connect).
        let mcp_config = mcp_servers_from_config(&loaded);
        let mcp_source = Arc::new(move || mcp_config.clone());
        // G-1 residual — stdio MCP servers spawn through the
        // location-bound Environment execution seam (ref `mcp/stdio.ts`
        // routes its spawns through `Environment.Service`'s spawner, so a
        // workspace-backed location runs its MCP servers inside the
        // workspace). Only the local driver ships today, so behavior is
        // byte-identical to the previous host-bound spawn; a bind
        // failure (unknown/destroyed workspace placement) falls back to
        // the local spawner rather than dying at boot.
        let workspace =
            Arc::new(crate::environment::WorkspaceService::new(Arc::clone(&self.projects)));
        let environment = crate::environment::Environment::with_workspace(workspace);
        let stdio = match environment.bind(location).await {
            Ok(driver) => driver.stdio,
            Err(cause) => {
                // oc-core carries no logger; a configuration defect here
                // is non-fatal (local fallback keeps MCP stdio alive).
                eprintln!("opencode: MCP stdio fell back to the local spawner: {cause}");
                Arc::new(crate::environment::stdio::LocalStdioSpawner)
            }
        };
        let mcp = McpRegistry::new((*self.bus).clone(), (*self.db).clone())
            .with_config_source(mcp_source)
            .with_stdio_spawner(stdio)
            .with_elicitation(crate::mcp::RegistryElicitation::adapter(Arc::new(forms.clone())));

        // AGENTS.md injection + skill table. The session-scoped services
        // (inbox, instructions, runner) publish through the
        // location-scoped bus handle so their frames carry the location
        // envelope (v2 `Bus.layer(ref)`); execution/usage stay global.
        let scoped_bus = (*self.bus).scoped(schema_location(location));
        let instructions = Arc::new(instructions::SessionInstructions::new(
            (*self.db).clone(),
            scoped_bus.clone(),
            worktree.clone(),
        ));
        // SKILL-URL (v2 SkillDiscovery): http(s) skill sources pull into
        // the hashed cache BEFORE the sync discover — the downloaded
        // roots arrive keyed by their config item, so discover scans
        // each at its position in document order. Non-URL items stay
        // directory sources inside discover; index failures log and
        // yield nothing (no offline fallback). Owned locals around the
        // await keep the assemble future's borrows argument-free.
        let skill_items: Vec<String> = loaded
            .entries
            .iter()
            .filter_map(|entry| match entry {
                oc_schema::config::Entry::Document(document) => document.info.skills.clone(),
                oc_schema::config::Entry::Directory(_) => None,
            })
            .flatten()
            .collect();
        let skill_cache_root = oc_util::global_roots::resolve().cache;
        let url_sources = skills_url::pull_url_sources(&skill_items, &skill_cache_root).await;
        let skills = Arc::new(skills::ConfigSkillTable::discover(
            &loaded,
            location.as_path(),
            &self.home,
            &url_sources,
        ));
        // The command table (CD-12/CD-34): config `commands` maps +
        // `{command,commands}/**/*.md` discovery; plugin registrations
        // apply below through the location plugin seam.
        let commands = Arc::new(commands::CommandTable::discover(&loaded));
        // G-193.5 (ref plugin/command.ts): the builtin `init`/`review`
        // commands, added AFTER config discovery (plugin `editor.add`
        // replaces same-name config commands).
        commands::seed_builtin_commands(&commands, location.as_path());
        // G-214 — the location's config `shell` key for `` !`cmd` ``
        // template interpolation (same selection as the shell tool).
        commands.set_config_shell(config_shell_of(&config_documents));

        // The bundle's background-task shutdown: `invalidate` rings it
        // (and the sender's drop fires it on an assemble error path), so
        // the cache-refresh loop and the reconcile below stop with the
        // bundle instead of leaking past it.
        let (bundle_shutdown, mut cache_shutdown) = tokio::sync::watch::channel(false);
        let mut reconcile_shutdown = cache_shutdown.clone();
        // G-257 — the warming loops' stop signal (same bundle watch).
        let warming_shutdown = cache_shutdown.clone();

        // G-224② (ref websearch.ts:93-100): session.deleted/moved evict
        // the websearch preferred-affinity cells (bounded map).
        websearch.subscribe_affinity_evictions(&self.bus, cache_shutdown.clone());

        // G-215 (ref CommandPlugin): every connected MCP prompt is a
        // `server:prompt` command; `mcp.prompts.changed` reloads the
        // slice (the subscription re-syncs from THIS location's
        // registry — the bus event itself may be any-location).
        commands::sync_mcp_prompt_commands(&commands, &mcp.prompts());
        {
            use futures::StreamExt as _;
            let mut prompts_changed =
                (*self.bus).subscribe_types(&[crate::bus::registry::MCP_PROMPTS_CHANGED]);
            let commands = Arc::clone(&commands);
            let mcp = mcp.clone();
            let mut stopped = cache_shutdown.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        event = prompts_changed.next() => {
                            if event.is_none() {
                                break;
                            }
                            commands::sync_mcp_prompt_commands(&commands, &mcp.prompts());
                        }
                        _ = stopped.wait_for(|flag| *flag) => break,
                    }
                }
            });
        }

        // The MCP summary cache feeding the context guidance source: the
        // raw per-server instructions × tool snapshots (name + codemode
        // flag). The ref fetches both per `load(permissions)` call
        // (mcp/instructions.ts:81-83); the refresh loop keeps the raw
        // pairing fresh (≤500ms staleness) while the permission filter
        // runs at instruction-read time with each session's merged
        // ruleset — tightened permissions cannot leak server guidance
        // into the system prompt.
        let mcp_cache: Arc<parking_lot::Mutex<Vec<McpServerRaw>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let mcp_for_cache = mcp.clone();
        let cache_for_refresh = Arc::clone(&mcp_cache);
        tokio::spawn(async move {
            loop {
                let summaries = mcp_for_cache
                    .instructions()
                    .await
                    .into_iter()
                    .map(|item| {
                        // The owning server's tools (`tool.server ===
                        // item.server`, instructions.ts:88) with their
                        // per-tool codemode flags.
                        let tools = mcp_for_cache
                            .tools()
                            .into_iter()
                            .filter(|tool| tool.server == item.server)
                            .map(|tool| McpToolSummary { name: tool.name, codemode: tool.codemode })
                            .collect::<Vec<_>>();
                        McpServerRaw { server: item.server, instructions: item.instructions, tools }
                    })
                    .collect::<Vec<_>>();
                *cache_for_refresh.lock() = summaries;
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
                    _ = cache_shutdown.changed() => break,
                }
            }
        });

        // Tool services (the six filesystem leaves' dependencies).
        // G-1 residual — the file tools route their fs operations through
        // the location-bound Environment Files seam (ref tool leaves run
        // on `Environment.Service`'s Files per location). Bind failure
        // (unknown/destroyed workspace placement) falls back to the local
        // driver like the stdio seam above — behavior stays byte-identical
        // for local workspaces.
        let tool_files = match environment.files(location).await {
            Ok(files) => files,
            Err(cause) => {
                eprintln!("opencode: file tools fell back to the local fs driver: {cause}");
                Arc::new(crate::environment::LocalFiles) as Arc<dyn crate::environment::Files>
            }
        };
        // G-82 — the engine-side progress recorder shared by the tools'
        // `ProgressFn` closures (created below, before any attempt exists)
        // and the location's session runner (whose step publishers fold
        // recorded progress into failure snapshots).
        let progress_log: crate::session::runner::publisher::ProgressLog =
            std::sync::Arc::new(std::sync::Mutex::new(Default::default()));
        let tool_services = Arc::new(ToolServices {
            directory: location.as_path().to_path_buf(),
            project_directory: worktree.clone(),
            home: self.home.clone(),
            access: crate::file_access::FileAccess::new(
                permission.clone(),
                location.as_path().to_path_buf(),
                worktree.clone(),
                self.home.clone(),
            ),
            permission: permission.clone(),
            mutation: Arc::new(crate::file_mutation::FileMutation::with_files(
                location.as_path().to_path_buf(),
                self.home.clone(),
                tool_files.clone(),
            )),
            files: tool_files,
            formatter: Arc::new(crate::formatter::BuiltinsFormatter::from_config_documents(
                location.as_path().to_path_buf(),
                worktree.clone(),
                &config_documents,
            )),
            instructions: Some(Arc::clone(&instructions) as Arc<dyn tool::InstructionInjection>),
            db: Some((*self.db).clone()),
            bus: Some((*self.bus).clone()),
        });

        // Subagent plumbing: the child-execution adapter resolves the
        // child's location services through the registry (children share
        // the parent's location).
        let subagents = Arc::new(SubagentJob::new(
            SessionStore::new((*self.db).clone()),
            SessionInbox::new((*self.db).clone(), (*self.bus).clone()),
            Arc::new(EngineChildExecution {
                services: self.services.clone(),
                location: location.clone(),
            }),
            Arc::new(crate::subagent_jobs_adapter::JobsAdapter(Arc::clone(&jobs))),
        ));

        // The graph: per-location globals carrying this location's plugin
        // supervisor (the v2 pre order) + per-location close ports.
        let inputs = Arc::new(PluginInputs {
            location: location.clone(),
            services: self.services.clone(),
            hooks: Arc::clone(&hooks),
            agents: Arc::clone(&agents),
            tools: Arc::clone(&tools),
            tool_services: Arc::clone(&tool_services),
            permission: permission.clone(),
            forms: forms.clone(),
            shell: shell.clone(),
            jobs: Arc::clone(&jobs),
            session_env: Arc::clone(&session_env),
            mcp: mcp.clone(),
            skills: Arc::clone(&skills),
            subagents: Arc::clone(&subagents),
            catalog: Arc::clone(&self.catalog),
            config_documents: config_documents.clone(),
            home: self.home.clone(),
            projects: Arc::clone(&self.projects) as Arc<dyn crate::project::ProjectStore>,
            ids: Arc::clone(&self.ids),
            websearch: Arc::clone(&websearch),
            progress_log: progress_log.clone(),
        });
        self.inputs.insert(location.clone(), Arc::clone(&inputs));
        let graph = self.build_graph(location.clone(), &inputs).await?;

        // The wave-12 plugin seam: the embedder's plugin host's
        // registration snapshot applies into THIS location's registries
        // (agents via plugin_apply, tool rows + executors natively, and
        // the guest hook subscriptions into the location's HookRegistry
        // — PLUG-D21: every dispatch site below reaches guest handlers
        // through the bridge forwarder) — BEFORE the Code Mode surface
        // so the snapshot shaping sees the plugin tools
        // (code-mode-eligible ones hide behind `execute` exactly like
        // MCP tools).
        if let Some(source) = &self.plugin_source {
            // PLUG-D07: THIS location's config layers resolve ITS plugin
            // operations — registrations from plugins not active here
            // stay out of the graph (v2's per-location activation over
            // the shared snapshot).
            let ops = crate::plugin_apply::LocationPluginOp::from_loaded(&loaded);
            let applied = crate::plugin_apply::apply_location_plugins(
                source.as_ref(),
                &hooks,
                &agents,
                &tools,
                Some(&commands),
                &mcp,
                &skills,
                &ops,
            )
            .await;
            let _ = applied; // diagnostics only (boot-trace reads the registry)
                             // The latest activation updates the guest's ctx.location
                             // view (the one-guest approximation of v2's per-instance
                             // hosts) — only when plugins are active for this location.
            let active = source.active_plugins(&ops);
            if active.as_ref().is_none_or(|ids| !ids.is_empty()) {
                source.location_activated(&location.as_path().display().to_string(), &project.id);
            }
            // G-24: the plugin-registered websearch providers land in
            // THIS location's WebSearch registry, and the integration
            // methods into the engine-level IntegrationHost — both
            // bridged onto the guest dispatcher (the execute/authorize
            // closures live in the guest process).
            if let Some(dispatcher) = source.hook_dispatcher() {
                let is_active = |plugin_id: &str| {
                    active.as_ref().is_none_or(|ids| ids.iter().any(|id| id == plugin_id))
                };
                let websearch_defs: Vec<_> = source
                    .websearch_providers()
                    .into_iter()
                    .filter(|definition| is_active(&definition.plugin_id))
                    .collect();
                if !websearch_defs.is_empty() {
                    crate::plugin_apply::apply_plugin_websearch_providers(
                        websearch.as_ref(),
                        &dispatcher,
                        &websearch_defs,
                    );
                }
                let integration_defs: Vec<_> = source
                    .integration_methods()
                    .into_iter()
                    .filter(|definition| is_active(&definition.plugin_id))
                    .collect();
                if !integration_defs.is_empty() {
                    crate::plugin_apply::apply_plugin_integration_methods(
                        &self.integration,
                        &dispatcher,
                        &integration_defs,
                    );
                }
                // G-384 — the `ctx.integration.transform` editor table
                // lands in the engine-level IntegrationHost; the ref
                // publishes `integration.updated` on every
                // registration AND disposal (integration.ts:355), so
                // the notify rides every non-empty apply pass.
                let integration_rows: Vec<_> = source
                    .integrations()
                    .into_iter()
                    .filter(|def| is_active(&def.plugin_id))
                    .collect();
                let integration_removals: Vec<_> = source
                    .integration_removals()
                    .into_iter()
                    .filter(|def| is_active(&def.plugin_id))
                    .collect();
                let integration_method_removals: Vec<_> = source
                    .integration_method_removals()
                    .into_iter()
                    .filter(|def| is_active(&def.plugin_id))
                    .collect();
                if !(integration_rows.is_empty()
                    && integration_removals.is_empty()
                    && integration_method_removals.is_empty())
                {
                    crate::plugin_apply::apply_plugin_integrations(
                        &self.integration,
                        &integration_rows,
                        &integration_removals,
                        &integration_method_removals,
                    );
                    self.integration.notify_updated().await;
                }
            }
        }

        // The Code Mode surface (wave 4): with a runtime attached, the
        // synthesized `execute` tool registers behind the standard
        // pipeline (before/after hooks + decode wrap it and every
        // nested call). The request shaping and the catalog instruction
        // key off the executor's presence.
        if let Some(runtime) = self.code_mode_runtime.clone() {
            crate::tool::codemode::register_code_mode_with_limits(
                &graph.tools,
                &graph.hooks,
                &tool_services,
                runtime,
                self.code_mode_timeout,
                crate::tool::codemode::ExecutionLimits::default(),
                // codemode/tool.ts:88 `context.progress({toolCalls})`.
                Some(tool_progress_channel(scoped_bus.clone(), progress_log.clone())),
            );
        }

        // Runner stack over the graph's registries.
        let store = SessionStore::new((*self.db).clone());
        let inbox = SessionInbox::new((*self.db).clone(), scoped_bus.clone());
        let deps = ContextDeps {
            clock: Arc::clone(&self.clock),
            discovery: {
                let discovery_location = location.as_path().to_path_buf();
                let discovery_project = worktree.clone();
                let discovery_home = self.home.clone();
                Arc::new(move || {
                    // CD-13 (scan-cd): the global AGENTS.md lives in the
                    // SHARED v2 global config dir (`{home}/.config/opencode`)
                    // — the same dir every other config consumer reads
                    // (boot.rs, handlers/config.rs, the Loader's GlobalDirs;
                    // ref `config/plugin/instruction.ts:38` =
                    // `{global.config}/AGENTS.md`). The suffixed
                    // `opencode-rust` dir is a one-generation back-compat
                    // read: consulted only when the v2 file is absent, so
                    // an install that only ever wrote the old path keeps
                    // its global instructions while the v2 file always
                    // wins when both exist.
                    let v2_global_file =
                        discovery_home.join(".config").join("opencode").join("AGENTS.md");
                    let global_file = if v2_global_file.is_file() {
                        v2_global_file
                    } else {
                        discovery_home
                            .join(".config")
                            .join(oc_util::global_roots::APP_NAME)
                            .join("AGENTS.md")
                    };
                    let scope = crate::config::instruction::Scope {
                        start: &discovery_location,
                        home: &discovery_home,
                        project_root: Some(discovery_project.as_path()),
                        global_file: &global_file,
                    };
                    match crate::config::instruction::discover(
                        &scope,
                        crate::config::instruction::DiscoveryFlags::all(),
                    ) {
                        crate::config::instruction::InstructionState::Available(files) => files
                            .into_iter()
                            .map(|file| (file.path.to_string_lossy().into_owned(), file.content))
                            .collect(),
                        crate::config::instruction::InstructionState::Unavailable => Vec::new(),
                    }
                })
            },
            environment: {
                let directory = location.as_path().to_path_buf();
                let project_directory = worktree.clone();
                let is_git = project.vcs.is_some();
                // G-455③ — ref `global.tmp` = `os.tmpdir() + "/" + app`
                // (util/global-roots.ts:17 — the TMPDIR-rooted app dir,
                // NOT the data root; the env instruction's "Prefer …"
                // line pins it in every ref cassette).
                let tmp = std::env::temp_dir().join("opencode");
                Arc::new(move || {
                    crate::session::runner::context::environment_block(
                        &directory.to_string_lossy(),
                        &project_directory.to_string_lossy(),
                        is_git,
                        &tmp.to_string_lossy(),
                    )
                })
            },
            catalog: Arc::clone(&self.catalog),
            mcp: {
                let cache = Arc::clone(&mcp_cache);
                Arc::new(move || cache.lock().clone())
            },
            skills: {
                let skills = Arc::clone(&skills);
                Arc::new(move || skills.list())
            },
            references: {
                let references = Arc::clone(&references);
                Arc::new(move || references.list())
            },
        };
        let context = Arc::new(SessionContext::new(
            (*self.db).clone(),
            scoped_bus.clone(),
            location.clone(),
            Arc::clone(&graph.agents),
            Arc::clone(&graph.tools),
            Arc::clone(&resolver),
            deps,
        ));
        // RV-G3 (image.ts `Image.node` in instance.ts): the location's
        // `media.image` config resolves the model-input image limits;
        // unset keys keep the REF defaults (autoResize 2000x2000 /
        // 5 MiB base64). Both the request seam (prompt.ts
        // `normalizeImageAttachment`) and the runner's tool settlement
        // (tool.ts `normalizeImages`) consume them.
        let image_limits = crate::image::Limits::from_config(
            &config_documents
                .iter()
                .rev()
                .find_map(|document| document.info.media.clone())
                .and_then(|media| media.image)
                .unwrap_or_default(),
        );
        let requests = Arc::new(
            SessionModelRequest::new(
                Arc::clone(&graph.hooks),
                Arc::clone(&graph.tools),
                self.app.clone(),
            )
            .with_image_limits(image_limits),
        );
        let compaction = Arc::new(SessionCompaction::new(
            (*self.db).clone(),
            (*self.bus).clone(),
            Arc::clone(&self.llm),
            Arc::clone(&requests),
            Arc::clone(&graph.agents),
            Arc::clone(&resolver),
            Arc::clone(&self.rng),
        ));
        // The config `compaction` key (v2 `ConfigCompactionPlugin`,
        // config/plugin/compaction.ts): every document's
        // `editor.configure({...})` spreads over the current settings —
        // per-key latest-wins across the location's documents
        // (`Config.latest` per key, not per section).
        if let Some(settings) = config_compaction_settings(&inputs.config_documents) {
            compaction.configure(settings);
        }
        let title = Arc::new(SessionTitle::new(
            (*self.db).clone(),
            (*self.bus).clone(),
            Arc::clone(&self.llm),
            Arc::clone(&requests),
            Arc::clone(&context),
            Arc::clone(&self.clock),
        ));
        // Ref (snapshot.ts scope():108-111): a location outside the
        // worktree is a typed error ("Location is outside the project"),
        // never a silent whole-repo widening of the snapshot scope. Ref
        // location directories are AbsolutePaths; resolve a relative
        // client spelling against the process cwd first (`fs.resolve`).
        let scope_directory = std::fs::canonicalize(location.as_path())
            .unwrap_or_else(|_| location.as_path().to_path_buf());
        let scope = crate::snapshot::location_scope(&worktree, &scope_directory)
            .ok_or_else(|| BootError::LocationOutsideProject(location.as_path().to_path_buf()))?;
        let snapshot: Arc<dyn SnapshotService> = Arc::new(
            crate::snapshot::GitSnapshotStore::open(
                &self.data_root,
                &project.id,
                &worktree,
                &scope,
            )
            .map_err(|error| {
                BootError::Database(crate::database::error::DbError::Pragma(error.to_string()))
            })?,
        );
        // G-362a — the config `snapshots` key (v2 `ConfigSnapshotPlugin`,
        // config/plugin/snapshot.ts:15-19): `Config.latest(entries,
        // "snapshots")` — whole-key latest across the location's
        // documents — flips the store's enabled gate
        // (snapshot.ts:83-87,115: with `snapshots:false`, `capture`
        // becomes a no-op returning `undefined` and restore stays gated
        // by the same flag; absent key keeps the default `true`).
        if let Some(enabled) =
            config_documents.iter().rev().find_map(|document| document.info.snapshots)
        {
            snapshot.configure(enabled);
        }
        let location_dir = location.as_path().to_path_buf();
        // G-257 — the warming keep-alive runtime (ref plugin/warming.ts):
        // opt-in via the config `warming` key; the one-shot generate
        // seam shares the location's context/requests/llm stack. The
        // account hooks ride the same session.context/generate/
        // compaction dispatches every model request makes.
        let warming_runtime = warming::warming_settings(&config_documents).map(|settings| {
            let generate = Arc::new(SessionGenerate::new(
                (*self.db).clone(),
                Arc::clone(&context),
                Arc::clone(&requests),
                Arc::clone(&self.llm),
            ));
            Arc::new(warming::WarmingRuntime::new(
                settings,
                generate,
                store.clone(),
                Arc::clone(&self.clock),
                warming_shutdown,
            ))
        });
        let runner = Arc::new(
            SessionRunner::new(
                (*self.db).clone(),
                scoped_bus.clone(),
                inbox.clone(),
                store.clone(),
                context,
                compaction,
                title,
                Arc::clone(&self.llm),
                requests,
                Arc::clone(&self.clock),
                Arc::clone(&self.rng),
                Arc::clone(&self.ids),
                Arc::new(move || !location_dir.exists()),
            )
            .with_snapshot(Arc::clone(&snapshot))
            .with_tool_output(Arc::clone(&self.tool_output))
            .with_image_limits(image_limits)
            // G-82 — the location's progress recorder (see
            // `tool_progress_channel`).
            .with_progress_log(progress_log)
            // `SessionPrompt.prepare` (RUNTIME-P01/P02): the
            // `session.prompt` hook + `@skill` resolution fire on the
            // consume boundary — the location's hook registry (guest
            // hooks ride the same seam, PLUG-D21) and the engine skill
            // table (built-ins + config discovery; plugin skills join
            // via PLUG-D35).
            .with_prompt_prepare(Arc::new(PromptPrepare::new(
                (*self.db).clone(),
                Arc::clone(&inputs.hooks),
                Arc::clone(&inputs.skills) as Arc<dyn crate::tool::skill::SkillTable>,
            ))),
        );
        let jobs_for_cancel = Arc::clone(&jobs);
        let execution = SessionExecution::with_clock(
            store.clone(),
            (*self.bus).clone(),
            inbox.clone(),
            Some(Arc::new(JobsCancel { jobs: jobs_for_cancel })),
            runner.drain_fn(),
            (Arc::clone(&self.ids), Arc::clone(&self.clock)),
        );

        // G-257 — the warming account hooks (ref warming.ts:103-105):
        // context + generate + compaction, the three request surfaces.
        // Registered for the location lifetime (dropped with the hook
        // registry when the bundle dies; the loops additionally watch
        // the bundle shutdown).
        if let Some(runtime) = &warming_runtime {
            let account: std::sync::Arc<
                dyn crate::hooks::HookHandler<crate::hooks::SessionContextEvent>,
            > = Arc::new(warming::WarmingAccountHook(Arc::clone(runtime)));
            let compaction_hook: std::sync::Arc<
                dyn crate::hooks::HookHandler<crate::hooks::SessionCompactionEvent>,
            > = Arc::new(warming::WarmingCompactionHook(Arc::clone(runtime)));
            std::mem::forget(
                inputs
                    .hooks
                    .register_session_context(
                        Arc::clone(&account),
                        crate::hooks::HookOptions::default(),
                    )
                    .await,
            );
            std::mem::forget(
                inputs
                    .hooks
                    .register_session_generate(account, crate::hooks::HookOptions::default())
                    .await,
            );
            std::mem::forget(
                inputs
                    .hooks
                    .register_session_compaction(
                        compaction_hook,
                        crate::hooks::HookOptions::default(),
                    )
                    .await,
            );
        }

        // MCP server reconcile (async connections) + tool bridge attach.
        // The reconcile observes the same bundle shutdown: an invalidate
        // stops the connection attempts together with the bundle.
        let mcp_for_reconcile = mcp.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = mcp_for_reconcile.reconcile() => {}
                _ = reconcile_shutdown.changed() => {}
            }
        });
        let _bridge = crate::mcp::McpToolBridge::install(
            &mcp,
            &graph.tools,
            &permission,
            &graph.hooks,
            &tool_services,
        );

        let services = Arc::new(LocationServices {
            graph,
            project,
            permission,
            forms,
            shell,
            jobs,
            session_env,
            mcp,
            skills,
            commands,
            instructions,
            snapshot,
            store,
            inbox,
            execution,
            runner,
            subagents,
            resolver,
            websearch,
            references,
        });
        let (effective, fresh_won) = self.services.insert(location.clone(), Arc::clone(&services));
        if fresh_won {
            self.location_shutdown.insert(location.clone(), bundle_shutdown);
            // RV-G2 (v2 LocationWatcher node): watch the location's VCS
            // HEAD/branch file, publishing `filesystem.changed` and
            // re-arming its activity. Stopped in `invalidate` (v2 scopes
            // the fiber to the location layer).
            if self.file_watcher.enabled() {
                let handle = crate::filesystem::location_watcher::LocationWatcher::spawn(
                    crate::filesystem::location_watcher::LocationWatcherInput {
                        watcher: Arc::clone(&self.file_watcher),
                        bus: (*self.bus).clone(),
                        activity: Arc::clone(&self.locations.globals().activity),
                        location: location.clone(),
                        vcs: services.project.vcs.clone(),
                        policy: Arc::clone(&self.watcher_policy),
                    },
                );
                self.location_watchers.insert(location.clone(), handle);
            }
        } else {
            // An incumbent bundle is already registered (a lifecycle race
            // even the assembly lock cannot exclude): stop the fresh
            // bundle's background tasks so it does not leak — the same
            // signal `invalidate` sends.
            let _ = bundle_shutdown.send(true);
        }
        Ok(effective)
    }

    async fn build_graph(
        &self,
        location: LocationRef,
        inputs: &Arc<PluginInputs>,
    ) -> Result<Arc<LocationGraph>, BootError> {
        // The pre plugins in the v2 internal.ts order: the six filesystem
        // leaves (patch, edit, glob, grep, read, write) then the wider
        // tool surface (opencode, mcp-resource, question, shell, skill,
        // subagent, webfetch, websearch) + the agent seeder.
        let mut pre = tool::builtin_plugins(Arc::clone(&inputs.tool_services));
        pre.push(opencode_plugin(inputs));
        pre.push(mcp_resource_plugin(inputs));
        pre.push(question_plugin(inputs));
        pre.push(shell_plugin(self, inputs));
        pre.push(skill_plugin(inputs));
        pre.push(subagent_plugin(inputs));
        pre.push(webfetch_plugin(inputs));
        pre.push(websearch_plugin(inputs));
        pre.push(agent_plugin(inputs));

        // Per-location globals: the shared handles + this location's
        // supervisor and close ports.
        let base = self.locations.globals();
        let globals = GlobalServices::new(
            Arc::clone(&base.db),
            Arc::clone(&base.bus),
            Arc::clone(&base.projects),
            Arc::clone(&base.catalog),
            Arc::clone(&base.clock),
            base.home.clone(),
            Arc::clone(&base.interruptor),
            Arc::clone(&base.config_cache),
            Arc::new(LocationPermissionPort { permission: inputs.permission.clone() }),
            Arc::new(LocationFormsPort { forms: inputs.forms.clone() }),
            PluginSupervisor::with_internal(pre, Vec::new()),
        );
        let generation = self.generation.fetch_add(1, Ordering::SeqCst);
        let graph = crate::location::LocationGraph::build_with_state(
            location,
            &globals,
            generation,
            crate::location::LocationStateSeed {
                hooks: Arc::clone(&inputs.hooks),
                agents: Arc::clone(&inputs.agents),
                tools: Arc::clone(&inputs.tools),
            },
        )
        .await?;
        Ok(self.locations.adopt(graph))
    }

    // -------------------------------------------------------------------
    // Server-shaped operations
    // -------------------------------------------------------------------

    /// `sessions.prompt`: admit a user prompt (steer) and await the
    /// execution's exit.
    pub async fn prompt(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
        message_id: &str,
        text: &str,
    ) -> Result<(), String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        services
            .inbox
            .admit(
                message_id,
                session_id.as_str(),
                oc_schema::session_inbox::Item::User {
                    payload: oc_schema::session_inbox::UserPayload {
                        text: text.to_string(),
                        files: None,
                        agents: None,
                        skills: None,
                        metadata: None,
                    },
                    delivery: oc_schema::session_inbox::Delivery::Steer,
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        services.execution.resume(session_id.as_str()).await.map_err(|error| error.to_string())
    }

    /// `sessions.interrupt`: interrupt the active execution as the user,
    /// awaiting settlement.
    pub async fn interrupt(&self, location: &LocationRef, session_id: &SessionId) -> bool {
        self.interrupt_with_reason(
            location,
            session_id,
            Some(oc_schema::session_event::InterruptReason::User),
        )
        .await
    }

    /// `sessions.interrupt` with an explicit reason.
    pub async fn interrupt_with_reason(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
        reason: Option<oc_schema::session_event::InterruptReason>,
    ) -> bool {
        let Ok(services) = self.location(location.clone()).await else { return false };
        services
            .execution
            .interrupt(
                session_id.as_str(),
                InterruptOptions { reason, await_settlement: true, ..InterruptOptions::default() },
            )
            .await
    }

    /// `sessions.create`-shaped convenience over the store.
    pub async fn create_session(
        &self,
        location: &LocationRef,
        input: CreateInput,
    ) -> Result<crate::database::schema::SessionRow, String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        match services.store.create(&(*services.graph.bus).clone(), input).await {
            Ok(crate::session::store::CreateOutcome::Created(row))
            | Ok(crate::session::store::CreateOutcome::Existing(row)) => Ok(row),
            Err(error) => Err(error.to_string()),
        }
    }

    /// `sessions.list`.
    pub async fn sessions(
        &self,
        location: &LocationRef,
        input: ListInput,
    ) -> Result<Vec<crate::database::schema::SessionRow>, String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        services.store.list(input).await.map_err(|error| error.to_string())
    }

    /// `sessions.get`.
    pub async fn session(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
    ) -> Result<Option<crate::database::schema::SessionRow>, String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        services.store.get(session_id.as_str()).await.map_err(|error| error.to_string())
    }

    /// `sessions.move`: admit a location-move item; the runner moves the
    /// session at the next safe boundary (the drain's Move handling).
    /// G-108①: delivery defaults to steer (`input.delivery ?? "steer"`,
    /// ref move.ts:127) — previously hardcoded Queue.
    /// 8 params mirror the ref's session.move inbox call shape (opencode.ts
    /// session.move) — bundling would diverge from the engine API surface.
    #[allow(clippy::too_many_arguments)]
    pub async fn move_session(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
        message_id: &str,
        destination: oc_schema::location::Ref,
        project_id: oc_schema::id::ProjectId,
        subpath: Option<oc_schema::common::RelativePath>,
        delivery: oc_schema::session_inbox::Delivery,
    ) -> Result<(), String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        services
            .inbox
            .admit(
                message_id,
                session_id.as_str(),
                oc_schema::session_inbox::Item::Move_ {
                    payload: oc_schema::session_inbox::MovePayload {
                        location: destination,
                        project_id,
                        subpath,
                    },
                    delivery,
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// `sessions.messages`.
    pub async fn messages(
        &self,
        location: &LocationRef,
        input: MessagesInput,
    ) -> Result<Vec<crate::database::schema::SessionMessageRow>, String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        services.store.messages(input).await.map_err(|error| error.to_string())
    }

    /// `session.revert` stage.
    pub async fn revert_stage(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
        message_id: &str,
        include_files: bool,
    ) -> Result<oc_schema::session_support::Revert, crate::session::revert::RevertError> {
        let services = self
            .location(location.clone())
            .await
            .map_err(|error| crate::session::revert::RevertError::Db(error.to_string()))?;
        let message_id = oc_schema::id::MessageId::parse(message_id.to_string())
            .unwrap_or_else(|error| oc_schema::id::MessageId(error.value));
        crate::session::revert::stage(
            &services.graph.db,
            &services.graph.bus,
            services.snapshot.as_ref(),
            session_id,
            &message_id,
            include_files,
        )
        .await
    }

    /// `session.revert` clear.
    pub async fn revert_clear(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
    ) -> Result<(), String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        crate::session::revert::clear(
            &services.graph.db,
            &services.graph.bus,
            services.snapshot.as_ref(),
            session_id,
        )
        .await
    }

    /// `session.revert` commit.
    pub async fn revert_commit(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
        state: &crate::session::revert::SessionRevertState,
    ) -> Result<(), String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        crate::session::revert::commit(&services.graph.bus, session_id, state).await
    }

    /// Permission ask list (pending requests for a session).
    pub fn permission_pending(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
    ) -> Vec<oc_schema::permission::Request> {
        let Some(services) = self.services.get(location) else { return Vec::new() };
        services.permission.for_session(session_id)
    }

    /// Permission reply.
    pub async fn permission_reply(
        &self,
        location: &LocationRef,
        input: ReplyInput,
    ) -> Result<(), String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        services.permission.reply(input).await.map_err(|error| error.to_string())
    }

    /// Forms: get one form.
    pub fn form_get(
        &self,
        location: &LocationRef,
        id: &oc_schema::id::FormId,
    ) -> Result<oc_schema::form::Info, String> {
        let services =
            self.services.get(location).ok_or_else(|| "location not assembled".to_string())?;
        services.forms.get(id).map_err(|error| error.to_string())
    }

    /// Forms: reply.
    pub async fn form_reply(
        &self,
        location: &LocationRef,
        id: &oc_schema::id::FormId,
        answer: oc_schema::form::Answer,
    ) -> Result<(), String> {
        let services =
            self.services.get(location).ok_or_else(|| "location not assembled".to_string())?;
        services.forms.reply(id, answer).await.map_err(|error| error.to_string())
    }

    /// The event feed: a bus subscription filtered by the latest version
    /// of each requested type (empty slice = everything).
    #[must_use]
    pub fn subscribe(&self, types: &[&str]) -> Subscription {
        if types.is_empty() {
            self.bus.subscribe()
        } else {
            self.bus.subscribe_types(types)
        }
    }

    /// Manual compaction: admit a `/compact` item and run it to
    /// completion.
    pub async fn compact(
        &self,
        location: &LocationRef,
        session_id: &SessionId,
    ) -> Result<(), String> {
        let services = self.location(location.clone()).await.map_err(|error| error.to_string())?;
        let input_id = self.ids.new_id("msg");
        services
            .inbox
            .admit_compaction(
                &input_id,
                session_id.as_str(),
                oc_schema::session_inbox::Delivery::Queue,
            )
            .await
            .map_err(|error| error.to_string())?;
        services.execution.resume(session_id.as_str()).await.map_err(|error| error.to_string())
    }
}

// ===========================================================================
// LocationServices
// ===========================================================================

/// One location's fully assembled service bundle.
pub struct LocationServices {
    pub graph: Arc<LocationGraph>,
    pub project: crate::project::Resolved,
    pub permission: Permission,
    pub forms: Forms,
    pub shell: Shell,
    pub jobs: Arc<Jobs>,
    pub session_env: Arc<crate::env::SessionEnv>,
    pub mcp: McpRegistry,
    pub skills: Arc<skills::ConfigSkillTable>,
    /// The command registry (v2 `Command.Service` state): config +
    /// markdown + plugin-registered commands.
    pub commands: Arc<commands::CommandTable>,
    pub instructions: Arc<instructions::SessionInstructions>,
    pub snapshot: Arc<dyn SnapshotService>,
    pub store: SessionStore,
    pub inbox: SessionInbox,
    pub execution: SessionExecution,
    pub runner: Arc<SessionRunner>,
    /// The subagent-job machinery (v2 `SubagentJob`) — command-sourced
    /// subagent spawns ride it exactly like the subagent tool.
    pub subagents: Arc<crate::session::subagent_job::SubagentJob>,
    /// This location's model resolver: the config overlay first, then the
    /// engine-level bindings (per-location provider wiring).
    pub resolver: Arc<dyn ModelResolver>,
    /// This location's websearch service (v2 `WebSearch.Service` — the
    /// server's `websearch.*` routes and the `websearch` tool share it).
    pub websearch: Arc<crate::tool::websearch::WebSearch>,
    /// This location's reference table (v2 `Reference.Service` is a
    /// location node — G-270②): plugin-applied engine sources plus this
    /// location's config documents; `GET /api/reference` and the session
    /// runner's reference face both read it.
    pub references: Arc<crate::reference::ReferenceService>,
}

// ===========================================================================
// Ports (the real implementations)
// ===========================================================================

/// The TTL sweeper's interruptor: interrupts every active execution of
/// the expired location and awaits settlement.
struct EngineInterruptor {
    services: ServiceRegistry,
}

#[async_trait::async_trait]
impl SessionInterruptor for EngineInterruptor {
    async fn interrupt(&self, location: &LocationRef, reason: &str) {
        let reason = match reason {
            "inactivity" => oc_schema::session_event::InterruptReason::Inactivity,
            _ => oc_schema::session_event::InterruptReason::Shutdown,
        };
        if let Some(services) = self.services.get(location) {
            for session_id in services.execution.active() {
                let _ = services
                    .execution
                    .interrupt(
                        &session_id,
                        InterruptOptions {
                            reason: Some(reason),
                            await_settlement: true,
                            ..Default::default()
                        },
                    )
                    .await;
            }
        }
    }

    async fn active_owners(&self, location: &LocationRef) -> bool {
        // The sweeper's post-interrupt re-check: after the owners settled,
        // only NEWLY admitted work keeps the location occupied.
        self.services.get(location).is_some_and(|services| !services.execution.active().is_empty())
    }
}

struct EngineConfigCache {
    generation: Arc<AtomicU64>,
}

impl ConfigCache for EngineConfigCache {
    fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
}

/// The per-location permission close (reject-all pending, v2 shutdown
/// step 1).
struct LocationPermissionPort {
    permission: Permission,
}

#[async_trait::async_trait]
impl PermissionPending for LocationPermissionPort {
    async fn close(&self) -> Vec<String> {
        self.permission.close().await;
        Vec::new()
    }

    async fn pending_count(&self) -> usize {
        self.permission.list().len()
    }

    fn permission(&self) -> Option<Permission> {
        Some(self.permission.clone())
    }
}

/// The per-location forms close (v2 shutdown step 2).
struct LocationFormsPort {
    forms: Forms,
}

#[async_trait::async_trait]
impl FormsPort for LocationFormsPort {
    async fn close(&self) -> Vec<String> {
        let _ = self.forms.close().await;
        Vec::new()
    }
}

/// The engine-level port placeholders (boot globals only; every adopted
/// graph carries its own per-location ports).
struct EngineLevelPermissionPort;

#[async_trait::async_trait]
impl PermissionPending for EngineLevelPermissionPort {
    async fn close(&self) -> Vec<String> {
        Vec::new()
    }

    async fn pending_count(&self) -> usize {
        0
    }
}

struct EngineLevelFormsPort;

#[async_trait::async_trait]
impl FormsPort for EngineLevelFormsPort {
    async fn close(&self) -> Vec<String> {
        Vec::new()
    }
}

// ===========================================================================
// CancelJobs + child execution
// ===========================================================================

struct JobsCancel {
    jobs: Arc<Jobs>,
}

#[async_trait::async_trait]
impl crate::session::execution::CancelJobs for JobsCancel {
    async fn cancel(&self, session_id: &str) {
        self.jobs.cancel_session(session_id).await;
    }
}

/// The subagent lane's child execution: children share the parent's
/// location, so resume/interrupt route through that location's execution
/// service.
struct EngineChildExecution {
    services: ServiceRegistry,
    location: LocationRef,
}

#[async_trait::async_trait]
impl ChildExecution for EngineChildExecution {
    async fn resume(&self, session_id: &str) -> Result<(), String> {
        let Some(services) = self.services.get(&self.location) else {
            return Err(format!("location not assembled: {}", self.location));
        };
        services.execution.resume(session_id).await.map(|_| ()).map_err(|error| error.to_string())
    }

    fn wake(&self, session_id: &str) {
        if let Some(services) = self.services.get(&self.location) {
            services.execution.wake(session_id, crate::session::inbox::Promotable::Input);
        }
    }

    async fn interrupt(&self, session_id: &str) {
        if let Some(services) = self.services.get(&self.location) {
            // G-251 — ref execution.ts:155 defaults the interrupt reason
            // to "user" (`options?.reason ?? "user"`). Passing
            // `Default::default()` (reason None) classified the child's
            // terminal event as reason "shutdown", which both mislabels
            // the wire event and skips the deliberate-stop cleanup the
            // settled hook performs for non-shutdown interrupts
            // (jobs.cancel + claim release, execution.rs settled).
            let _ = services
                .execution
                .interrupt(
                    session_id,
                    InterruptOptions {
                        reason: Some(oc_schema::session_event::InterruptReason::User),
                        await_settlement: true,
                        ..Default::default()
                    },
                )
                .await;
        }
    }
}

// ===========================================================================
// The pre plugins beyond the six filesystem leaves
// ===========================================================================

/// `opencode` tools (namespace `opencode`: session_rename, session_move,
/// models — tool/plugin/opencode.ts).
fn opencode_plugin(inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let inputs = Arc::clone(inputs);
    InternalPlugin::new("opencode.tool.opencode", move |hooks, ports| {
        let db = inputs.tool_services.db.clone().expect("tool services db");
        let bus = inputs.tool_services.bus.clone().expect("tool services bus");
        let bus_events = Arc::new(crate::project::BusProjectEvents::new(bus.clone()));
        // `draft.namespace({...})` (ref tool/plugin/opencode.ts:84-88,
        // G-106②): the one core namespace with a description — it rides
        // the Code Mode catalog's namespace lines.
        ports.tools.register_namespace_description(
            "opencode",
            "Tools for managing OpenCode itself, such as working with sessions, searching the available models, and reading MCP resources.",
        );
        tool::register_builtin(
            ports.tools,
            hooks,
            &inputs.tool_services,
            opencode_tools::session_rename_tool(SessionStore::new(db.clone()), bus.clone()),
        )?;
        tool::register_builtin(
            ports.tools,
            hooks,
            &inputs.tool_services,
            opencode_tools::session_move_tool(opencode_tools::SessionMoveServices {
                store: SessionStore::new(db.clone()),
                inbox: crate::session::inbox::SessionInbox::new(db, bus),
                execution: Arc::new(EngineChildExecution {
                    services: inputs.services(),
                    location: inputs.location(),
                }),
                projects: crate::project::Resolver::new(Arc::clone(&inputs.projects), bus_events),
                home: inputs.home.clone(),
                ids: Arc::clone(&inputs.ids),
            }),
        )?;
        tool::register_builtin(
            ports.tools,
            hooks,
            &inputs.tool_services,
            // G-86 — the session store backing the models tool's
            // own-provider resolution (session.model.providerID).
            opencode_tools::models_tool(
                inputs.catalog.as_ref().clone(),
                crate::session::store::SessionStore::new(
                    inputs.tool_services.db.clone().expect("tool services db"),
                ),
            ),
        )?;
        // G-266③ — ref tool/plugin/opencode.ts:71-81: the worktree
        // guidance SystemPart is pushed on EVERY context/generate/
        // compaction event, so Code Mode sessions keep the
        // session_move migration hint. `WORKTREE_GUIDANCE` was a dead
        // constant before this wiring.
        opencode_tools::register_worktree_guidance(hooks);
        Ok(())
    })
}

fn mcp_resource_plugin(inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let inputs = Arc::clone(inputs);
    InternalPlugin::new("opencode.tool.mcp-resource", move |hooks, ports| {
        // G-191: the mcp-resource tools register through the standard
        // pipeline (hooks + decodeInput + normalizeContent), matching
        // ref's `editor.add` registration (mcp-resource.ts:17,49).
        crate::tool::mcp_resource::register(
            ports.tools,
            hooks,
            &inputs.tool_services,
            inputs.mcp.clone(),
            inputs.permission.clone(),
        )
    })
}

fn question_plugin(inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let inputs = Arc::clone(inputs);
    InternalPlugin::new("opencode.tool.question", move |hooks, ports| {
        tool::register_builtin(
            ports.tools,
            hooks,
            &inputs.tool_services,
            question::tool(inputs.forms.clone()),
        )
    })
}

fn shell_plugin(engine: &Engine, inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let inputs = Arc::clone(inputs);
    let bus = (*engine.bus).clone();
    InternalPlugin::new("opencode.tool.shell", move |hooks, ports| {
        // `experimental.portable_shell_scanner` (default false) and the
        // config `shell` key — consumed from the location's config
        // snapshot (shell.ts prepare / ConfigShellPlugin).
        let experimental = config_experimental(&inputs.config_documents);
        let config_shell = config_shell_of(&inputs.config_documents);
        let config_shell_context = config_shell.clone();
        let deps = Arc::new(ShellToolServices {
            shell: inputs.shell_for_tools(),
            jobs: (*inputs.jobs).clone(),
            env: (*inputs.session_env).clone(),
            portable_scanner: experimental.portable_shell_scanner.unwrap_or(false),
            config_shell: config_shell.clone(),
            synthetic: Arc::new(BusSyntheticPublisher { bus: bus.clone() }),
            // shell.ts:217 `context.progress({shellID})` — the same
            // runner-level channel the subagent tool uses.
            progress: Some(tool_progress_channel(bus.clone(), inputs.progress_log.clone())),
        });
        tool::register_builtin(
            ports.tools,
            hooks,
            &inputs.tool_services,
            crate::tool::shell::tool(deps),
        )?;
        // The dynamic description refresh (shell.ts:280-288): on every
        // session context/compaction/generate event the `shell` tool's
        // description is rewritten with the freshly resolved compat shell
        // name — a config change to `shell` reaches the model on the next
        // request without re-registering the tool.
        let refresh =
            crate::hooks::fn_hook(move |event: &mut crate::hooks::SessionContextEvent| {
                if let Some(tool) = event.tools.get_mut(crate::tool::shell::NAME) {
                    crate::tool::shell::refresh_description(config_shell_context.as_deref(), tool);
                }
                Ok(())
            });
        let refresh_compaction =
            crate::hooks::fn_hook(move |event: &mut crate::hooks::SessionCompactionEvent| {
                if let Some(tool) = event.context.tools.get_mut(crate::tool::shell::NAME) {
                    crate::tool::shell::refresh_description(config_shell.as_deref(), tool);
                }
                Ok(())
            });
        // Registrations live for the location lifetime (dropped with the
        // graph) — the same pattern the subagent description hook uses.
        // REF hooks context + compaction + generate (shell.ts:286-288);
        // `SessionGenerateEvent` is the context event type.
        std::mem::forget(futures::executor::block_on(hooks.register_session_context(
            std::sync::Arc::clone(&refresh),
            crate::hooks::HookOptions::default(),
        )));
        std::mem::forget(futures::executor::block_on(
            hooks.register_session_generate(refresh, crate::hooks::HookOptions::default()),
        ));
        std::mem::forget(futures::executor::block_on(hooks.register_session_compaction(
            refresh_compaction,
            crate::hooks::HookOptions::default(),
        )));
        Ok(())
    })
}

fn skill_plugin(inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let inputs = Arc::clone(inputs);
    InternalPlugin::new("opencode.tool.skill", move |hooks, ports| {
        tool::register_builtin(
            ports.tools,
            hooks,
            &inputs.tool_services,
            skill_tool::tool(Arc::clone(&inputs.skills) as Arc<dyn SkillTable>),
        )
    })
}

/// The runner-level `context.progress` channel (step.ts:96): a tool's
/// progress payload lands as an ephemeral `session.tool.progress` event
/// on the bus carrying the tool CALL id (G-74; shared by the shell,
/// websearch, codemode, and subagent tools). G-82: the payload is ALSO
/// recorded into the location's [`publisher::ProgressLog`] — the
/// registration-time stand-in for `publisher.progress(call.id, update)`
/// (publish-llm-event.ts:562-572) — so failure snapshots and the
/// subagent abort suffix observe the live metadata.
fn tool_progress_channel(
    bus: crate::bus::Bus,
    log: crate::session::runner::publisher::ProgressLog,
) -> tool::ProgressFn {
    Arc::new(move |context: &crate::location::ToolCallContext, metadata| {
        {
            let record: crate::session::runner::Record = match &metadata {
                serde_json::Value::Object(fields) => {
                    fields.iter().map(|(key, value)| (key.clone(), value.clone())).collect()
                }
                other => vec![("value".to_string(), other.clone())].into_iter().collect(),
            };
            let mut locked = log.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            locked
                .insert((context.session_id.as_str().to_string(), context.call_id.clone()), record);
        }
        let data = serde_json::json!({
            "sessionID": context.session_id.as_str(),
            "assistantMessageID": context.message_id,
            "id": context.call_id,
            "metadata": metadata,
        });
        let bus = bus.clone();
        tokio::spawn(async move {
            let def = crate::bus::registry::by_type_latest("session.tool.progress")
                .unwrap_or_else(|| panic!("no session.tool.progress definition"));
            let _ = bus.publish(def, data, crate::bus::PublishOptions::default()).await;
        });
    })
}

fn subagent_plugin(inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let inputs = Arc::clone(inputs);
    InternalPlugin::new("opencode.tool.subagent", move |hooks, ports| {
        let db = inputs.tool_services.db.clone().expect("tool services db");
        let bus = inputs.tool_services.bus.clone().expect("tool services bus");
        let progress_bus = bus.clone();
        let models = Arc::new(CatalogModelSource { catalog: Arc::clone(&inputs.catalog) });
        let agents = Arc::clone(&inputs.agents);
        let deps = crate::tool::subagent::SubagentDeps {
            store: SessionStore::new(db.clone()),
            inbox: SessionInbox::new(db, bus),
            execution: Arc::new(EngineChildExecution {
                services: inputs.services(),
                location: inputs.location(),
            }),
            jobs: Arc::new(crate::subagent_jobs_adapter::JobsAdapter(Arc::clone(&inputs.jobs))),
            subagents: Arc::clone(&inputs.subagents),
            models,
            permission: inputs.permission.clone(),
            // `experimental.subagent_depth` (default 1) — subagent.ts:129.
            depth: {
                let experimental = config_experimental(&inputs.config_documents);
                Arc::new(move || experimental.subagent_depth.unwrap_or(1))
            },
            agents: Arc::new(move || {
                agents.list().into_iter().filter(|info| !info.hidden).collect()
            }),
            // v2's runner-level `progress: (update) => publisher.progress(
            // call.id, update)` (step.ts:96): the subagent tool's
            // `context.progress({sessionID, status: "running"})` lands as
            // an ephemeral `session.tool.progress` on the bus — the LIVE
            // metadata the TUI's subagent card click surface reads
            // (metadata.sessionID arms NavigateToSession while the child
            // runs; beta.13 bug 2 left this unwired, so a RUNNING card
            // was not clickable). G-82: also recorded into the location's
            // progress log so failure snapshots / abort suffixes observe
            // it.
            progress: Some(tool_progress_channel(
                progress_bus.clone(),
                inputs.progress_log.clone(),
            )),
            interrupt: None,
        };
        // G-191: the subagent tool registers through the standard
        // pipeline (hooks + decodeInput + normalizeContent), matching
        // ref's `editor.add` registration (subagent.ts:102).
        crate::tool::subagent::register(
            ports.tools,
            hooks,
            &inputs.tool_services,
            Arc::new(crate::tool::subagent::SubagentTool::new(deps)),
        )?;
        // The `Available subagents` description hook (subagent.ts:282-306):
        // the selected agent's context lists the subagent-eligible,
        // non-hidden, not-denied agents (sorted by id) under the
        // `subagent` tool's description — the surface that makes
        // CONFIG-defined agents visible to the model (corpus3 #38).
        let registry = Arc::clone(&inputs.agents);
        let describe_registry = Arc::clone(&inputs.agents);
        let describe =
            crate::hooks::fn_hook(move |event: &mut crate::hooks::SessionContextEvent| {
                let Some(tool) = event.tools.get_mut(crate::tool::subagent::NAME) else {
                    return Ok(());
                };
                let Some(selected) = describe_registry.resolve(Some(event.agent.as_str())) else {
                    return Ok(());
                };
                let agents = describe_registry.list();
                tool.description = crate::subagent::append_available_subagents(
                    &tool.description,
                    &agents,
                    &selected.permissions,
                );
                Ok(())
            });
        let compaction =
            crate::hooks::fn_hook(move |event: &mut crate::hooks::SessionCompactionEvent| {
                let Some(tool) = event.context.tools.get_mut(crate::tool::subagent::NAME) else {
                    return Ok(());
                };
                let Some(selected) = registry.resolve(Some(event.context.agent.as_str())) else {
                    return Ok(());
                };
                let agents = registry.list();
                tool.description = crate::subagent::append_available_subagents(
                    &tool.description,
                    &agents,
                    &selected.permissions,
                );
                Ok(())
            });
        // Registrations live for the location lifetime (dropped with
        // the graph) — the same pattern patch.rs uses. The ref hooks
        // context + compaction + generate (subagent.ts:302-304);
        // `SessionGenerateEvent` is the context event type.
        std::mem::forget(futures::executor::block_on(hooks.register_session_context(
            std::sync::Arc::clone(&describe),
            crate::hooks::HookOptions::default(),
        )));
        std::mem::forget(futures::executor::block_on(
            hooks.register_session_generate(describe, crate::hooks::HookOptions::default()),
        ));
        std::mem::forget(futures::executor::block_on(
            hooks.register_session_compaction(compaction, crate::hooks::HookOptions::default()),
        ));
        Ok(())
    })
}

fn webfetch_plugin(inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let inputs = Arc::clone(inputs);
    InternalPlugin::new("opencode.tool.webfetch", move |hooks, ports| {
        tool::register_builtin(ports.tools, hooks, &inputs.tool_services, webfetch::tool())
    })
}

fn websearch_plugin(inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let inputs = Arc::clone(inputs);
    InternalPlugin::new("opencode.tool.websearch", move |hooks, ports| {
        let search = Arc::clone(&inputs.websearch);
        let progress = inputs
            .tool_services
            .bus
            .clone()
            .map(|bus| tool_progress_channel(bus, inputs.progress_log.clone()));
        tool::register_builtin(
            ports.tools,
            hooks,
            &inputs.tool_services,
            websearch::tool(Arc::new(
                websearch::WebSearchExecute::new(search, inputs.forms.clone())
                    .with_progress(progress),
            )),
        )?;
        // G-192 — ref websearch.ts:184-192: when websearch is disabled
        // (config `websearch: false` or the selection form's "Disable"
        // answer), the `websearch` tool is REMOVED from the tool list on
        // every context/compaction/generate hook — the disable choice
        // must reach the model's request tool list.
        let disable = Arc::new(websearch::DisableHook { search: Arc::clone(&inputs.websearch) });
        let disable_compaction =
            Arc::new(websearch::DisableHook { search: Arc::clone(&inputs.websearch) });
        let disable_generate =
            Arc::new(websearch::DisableHook { search: Arc::clone(&inputs.websearch) });
        // Registrations live for the location lifetime (dropped with the
        // graph) — the same pattern the subagent description hook uses.
        std::mem::forget(futures::executor::block_on(
            hooks.register_session_context(disable, crate::hooks::HookOptions::default()),
        ));
        std::mem::forget(futures::executor::block_on(
            hooks.register_session_generate(disable_generate, crate::hooks::HookOptions::default()),
        ));
        std::mem::forget(futures::executor::block_on(hooks.register_session_compaction(
            disable_compaction,
            crate::hooks::HookOptions::default(),
        )));
        Ok(())
    })
}

/// The config `shell` key (v2 `ConfigShellPlugin`, config/plugin/shell.ts
/// — `ShellSelect.transform(editor => editor.configure(configured))`): the
/// LAST document owning the key (`Config.latest`).
fn config_shell_of(documents: &[oc_schema::config::Document]) -> Option<String> {
    documents
        .iter()
        .rev()
        .find_map(|document| document.info.shell.clone().filter(|shell| !shell.is_empty()))
}

/// The config `compaction` key (v2 `ConfigCompactionPlugin`,
/// config/plugin/compaction.ts:15-22): each document's
/// `editor.configure({ ...present keys })` spreads over the running
/// settings, so a key only changes when a LATER document owns it —
/// per-key latest-wins, the section never resets wholesale. `None`
/// when no document configures compaction (service defaults).
fn config_compaction_settings(
    documents: &[oc_schema::config::Document],
) -> Option<crate::session::runner::compaction::Settings> {
    let mut settings: Option<crate::session::runner::compaction::Settings> = None;
    for document in documents {
        let Some(compaction) = document.info.compaction.as_ref() else { continue };
        let current = settings.get_or_insert_with(Default::default);
        if let Some(auto) = compaction.auto {
            current.auto = auto;
        }
        if let Some(buffer) = compaction.buffer {
            current.buffer = Some(i64::try_from(buffer).unwrap_or(i64::MAX));
        }
        if let Some(tokens) = compaction.keep.as_ref().and_then(|keep| keep.tokens) {
            current.keep = i64::try_from(tokens).unwrap_or(i64::MAX);
        }
    }
    settings
}

/// The config `experimental` key (`Config.latest(entries, "experimental")`):
/// the LAST document owning the key — whole-key shadowing, like v2.
fn config_experimental(
    documents: &[oc_schema::config::Document],
) -> oc_schema::config::Experimental {
    documents
        .iter()
        .rev()
        .find_map(|document| document.info.experimental.clone())
        .unwrap_or_default()
}

/// The config `websearch` selection (v2 `ConfigWebSearchPlugin`,
/// config/plugin/websearch.ts): the LAST document owning the key
/// (`Config.latest`); `false` disables, otherwise the provider id or
/// `"random"`.
fn config_websearch_selection(
    documents: &[oc_schema::config::Document],
) -> Option<crate::tool::websearch::Selection> {
    documents.iter().rev().find_map(|document| {
        let selection = document.info.websearch.as_ref()?;
        match selection {
            oc_schema::config::websearch::WebSearchSelection::Disabled => {
                Some(crate::tool::websearch::Selection::Disabled)
            }
            oc_schema::config::websearch::WebSearchSelection::Info(info) => {
                Some(match info.provider {
                    oc_schema::config::websearch::WebSearchProvider::Random => {
                        crate::tool::websearch::Selection::Random
                    }
                    oc_schema::config::websearch::WebSearchProvider::Id(ref id) => {
                        crate::tool::websearch::Selection::Provider(id.clone())
                    }
                })
            }
        }
    })
}

/// The agent-seeding plugin (v2 `opencode.agent`): builtins + config
/// markdown agents.
fn agent_plugin(inputs: &Arc<PluginInputs>) -> InternalPlugin {
    let documents = inputs.config_documents.clone();
    let home = inputs.home.clone();
    InternalPlugin::new("opencode.agent", move |_hooks, ports| {
        // G-265 — the ref's `Global.Service` roots (env-derived, the
        // same source BootOptions uses) feed the four global
        // external_directory allows.
        let roots = oc_util::global_roots::resolve();
        seed_builtin_agents(ports.agents, &home, &roots);
        let mut editor = RegistryAgentEditor::new(Arc::clone(ports.agents), roots);
        crate::config::agent_md::transform(&documents, &home, &mut editor);
        if let Some(default) = editor.default.clone() {
            ports.agents.set_default(Some(oc_schema::id::AgentId::parse(default)));
        }
        Ok(())
    })
}

/// `sessions.synthetic` publisher for shell notifications.
struct BusSyntheticPublisher {
    bus: Bus,
}

impl SyntheticPublisher for BusSyntheticPublisher {
    fn publish(
        &self,
        session_id: &str,
        description: &str,
        text: &str,
        metadata: serde_json::Value,
        notification_id: Option<&str>,
    ) {
        let bus = self.bus.clone();
        let data = serde_json::json!({
            "sessionID": session_id,
            "text": text,
            "description": description,
            "metadata": metadata,
        });
        let _ = notification_id;
        tokio::spawn(async move {
            let def = crate::bus::registry::by_type_latest("session.synthetic")
                .unwrap_or_else(|| panic!("no session.synthetic definition"));
            let _ = bus.publish(def, data, crate::bus::PublishOptions::default()).await;
        });
    }
}

/// The managed-policy `provider.use` deny surface on model resolution
/// (CONFIG-C7, policy.ts:44-52): a denied provider never resolves —
/// the resolution error carries the policy's message, exactly like a
/// provider removed from the catalog by v2's transform.
struct ManagedPolicyModelResolver {
    inner: Arc<dyn ModelResolver>,
    policies: Arc<dyn Fn() -> Vec<crate::config::managed_policy::Statement> + Send + Sync>,
}

impl ManagedPolicyModelResolver {
    fn check(
        &self,
        reference: &oc_schema::model::Ref,
    ) -> Result<(), crate::session::runner::ModelError> {
        let policies = (self.policies)();
        match managed_policy::provider_denied(&policies, reference.provider_id.as_str()) {
            Some(denied) => Err(crate::session::runner::ModelError::Resolver(format!(
                "Blocked by configuration policy: {} (provider.use deny on {})",
                denied.message, reference.provider_id
            ))),
            None => Ok(()),
        }
    }
}

impl ModelResolver for ManagedPolicyModelResolver {
    fn resolve(
        &self,
        session: &crate::database::schema::SessionRow,
    ) -> Result<ResolvedModel, crate::session::runner::ModelError> {
        self.inner.resolve(session)
    }

    fn resolve_selected(
        &self,
        session: &crate::database::schema::SessionRow,
        reference: &oc_schema::model::Ref,
    ) -> Result<ResolvedModel, crate::session::runner::ModelError> {
        self.check(reference)?;
        self.inner.resolve_selected(session, reference)
    }
}

/// The subagent lane's model source over the catalog.
struct CatalogModelSource {
    catalog: Arc<Catalog>,
}
impl crate::subagent::ModelSource for CatalogModelSource {
    fn model(&self, provider_id: &str, model_id: &str) -> Option<crate::subagent::ModelEntry> {
        crate::subagent::ModelSource::model(self.catalog.as_ref(), provider_id, model_id)
    }
}

// ===========================================================================
// Agent seeding (v2 plugin/agent.ts)
// ===========================================================================

const PROMPT_TITLE: &str = "You are a title generator. You output ONLY a thread title. Nothing else.\n\n<task>\nGenerate a brief title that would help the user find this conversation later.\n\nFollow all rules in <rules>\nUse the <examples> so you know what a good title looks like.\nYour output must be:\n- A single line\n- <=50 characters\n- No explanations\n</task>\n\n<rules>\n- you MUST use the same language as the user message you are summarizing\n- Title must be grammatically correct and read naturally - no word salad\n- Never include tool names in the title (e.g. \"read tool\", \"bash tool\", \"edit tool\")\n- Focus on the main topic or question the user needs to retrieve\n- Vary your phrasing - avoid repetitive patterns like always starting with \"Analyzing\"\n- When a file is mentioned, focus on WHAT the user wants to do WITH the file, not just that they shared it\n- Keep exact: technical terms, numbers, filenames, HTTP codes\n- Remove: the, this, my, a, an\n- Never assume tech stack\n- Never use tools\n- NEVER respond to questions, just generate a title for the conversation\n- The title should NEVER include \"summarizing\" or \"generating\" when generating a title\n- DO NOT SAY YOU CANNOT GENERATE A TITLE OR COMPLAIN ABOUT THE INPUT\n- Always output something meaningful, even if the input is minimal.\n- If the user message is short or conversational (e.g. \"hello\", \"lol\", \"what's up\", \"hey\"):\n  -> create a title that reflects the user's tone or intent (such as Greeting, Quick check-in, Light chat, Intro message, etc.)\n</rules>\n\n<examples>\n\"debug 500 errors in production\" -> Debugging production 500 errors\n\"refactor user service\" -> Refactoring user service\n\"why is app.js failing\" -> app.js failure investigation\n\"implement rate limiting\" -> Rate limiting implementation\n\"how do I connect postgres to my API\" -> Postgres API connection\n\"best practices for React hooks\" -> React hooks best practices\n\"@src/credential.ts can you add refresh token support\" -> Credential refresh token support\n\"@utils/parser.ts this is broken\" -> Parser bug fix\n\"look at @config.json\" -> Config review\n\"@App.tsx add dark mode toggle\" -> Dark mode toggle in App\n</examples>";

/// `PROMPT_EXPLORE` (ref plugin/agent.ts:8-18; the wording matches the
/// ref text — one G-396 drift ("write", not "writes") corrected).
const PROMPT_EXPLORE: &str = "You are a file search specialist. You excel at thoroughly navigating and exploring codebases.\n\nGuidelines:\n- Your role is EXCLUSIVELY to search and analyze\n- Parallelize independent tool calls for searches and reads whenever possible\n- Adapt your search approach based on the thoroughness level specified by the caller\n- Return file paths as absolute paths in your final response\n- You MUST NOT create, modify, delete, move, or copy files, including temporary files and reports\n- Shell commands MUST be read-only. NEVER run commands that write files or change system state\n\nComplete the user's search request efficiently and report your findings clearly.";

/// `PROMPT_SUMMARY` (ref plugin/agent.ts:65-75, copied verbatim).
const PROMPT_SUMMARY: &str = "Summarize what was done in this conversation. Write like a pull request description.\n\nRules:\n- 2-3 sentences max\n- Describe the changes made, not the process\n- Do not mention running tests, builds, or other validation steps\n- Do not explain what the user asked for\n- Write in first person (I added..., I fixed...)\n- Never ask questions or add new questions\n- If the conversation ends with an unanswered question to the user, preserve that exact question\n- If the conversation ends with an imperative statement or request to the user (e.g. \"Now please run the command and paste the console output\"), always include that exact request in the summary";

/// Seeds the v2 builtin agents (`opencode.agent` plugin): build
/// (default), general + explore (subagents), plan, compaction, title,
/// summary (hidden primaries).
///
/// G-265 — ref agent.ts:59-83: EVERY agent registered through the
/// editor's `update` seeds `[...Info.default(id).permissions,
/// ...permissions]` — the four global `external_directory` allows
/// (shell output, tool output, tmp, config; under findLast they beat
/// the baseline ask). The globals sit right after the schema baseline
/// and BEFORE the per-agent mutator rules — except `explore`, whose
/// mutator filters the seeded allows and re-appends them at the TAIL
/// via `Permission.merge` (plugin/agent.ts:99-126), where they must
/// land to take effect under the trailing `external_directory * ask`.
fn seed_builtin_agents(
    agents: &Arc<crate::location::AgentRegistry>,
    home: &std::path::Path,
    roots: &oc_util::global_roots::Roots,
) {
    let globals = crate::file_access::default_agent_external_allows(roots);
    // The default agent starts from `Agent.Info.default` (v2's schema
    // defaults: allow everything, ask for external_directory outside the
    // sandbox globs, ask for env files) — the permission goldens pin
    // these rules.
    let mut build = oc_schema::agent::Info::default_for(oc_schema::id::AgentId::parse("build"));
    build.name = oc_schema::id::AgentName::parse("Build");
    build.description =
        Some("The default agent. Executes tools based on configured permissions.".into());
    build.permissions.extend(globals.iter().cloned());
    build.permissions.push(rule("question", "*", oc_schema::permission::Effect::Allow));
    agents.set(build);

    let mut general = agent_info("general", "General", oc_schema::agent::Mode::Subagent, false);
    general.description = Some(
        "General-purpose agent for researching complex questions and executing multi-step tasks. Use this agent to execute multiple units of work in parallel."
            .into(),
    );
    general.permissions.extend(globals.iter().cloned());
    general.permissions.push(rule("question", "*", oc_schema::permission::Effect::Deny));
    general.permissions.push(rule("subagent", "*", oc_schema::permission::Effect::Deny));
    agents.set(general);

    // ref plugin/agent.ts:99-126 — read-only explore gate: deny-all,
    // then allow the search/read tools, ask for env files (the
    // `*.env.example` escape hatch), deny subagents; external
    // directories ask (fresh native registry — no config allows to
    // preserve). G-265: the four global allows re-append AFTER the ask
    // (the mutator's `Permission.merge(..., [...externalDirectories])`
    // tail, plugin/agent.ts:123), so shell/tool-output/tmp/config
    // reads stay ask-free.
    let mut explore = agent_info("explore", "Explore", oc_schema::agent::Mode::Subagent, false);
    explore.description = Some(
        "Fast agent specialized for exploring codebases. Use this when you need to quickly find files by patterns (eg. \"src/components/**/*.tsx\"), search code for keywords (eg. \"API endpoints\"), or answer questions about the codebase (eg. \"how do API endpoints work?\"). When calling this agent, specify the desired thoroughness level: \"quick\" for basic searches, \"medium\" for moderate exploration, or \"very thorough\" for comprehensive analysis across multiple locations and naming conventions."
            .into(),
    );
    explore.system = Some(PROMPT_EXPLORE.to_string());
    // G-396 — the update-seed head globals: ref creates explore through
    // `Agent.Editor.update`, which seeds `Agent.Info.default` + the four
    // global allows BEFORE the mutator runs (agent.ts:76-83). The
    // mutator's own `Permission.merge` tail re-appends them (no dedup in
    // ref — the head copies are shadowed by the trailing
    // `external_directory * ask` but still on the wire).
    explore.permissions.extend(globals.iter().cloned());
    explore.permissions.push(rule("*", "*", oc_schema::permission::Effect::Deny));
    explore.permissions.push(rule("shell", "*", oc_schema::permission::Effect::Allow));
    explore.permissions.push(rule("grep", "*", oc_schema::permission::Effect::Allow));
    explore.permissions.push(rule("glob", "*", oc_schema::permission::Effect::Allow));
    explore.permissions.push(rule("webfetch", "*", oc_schema::permission::Effect::Allow));
    explore.permissions.push(rule("websearch", "*", oc_schema::permission::Effect::Allow));
    explore.permissions.push(rule("read", "*", oc_schema::permission::Effect::Allow));
    explore.permissions.push(rule("read", "*.env", oc_schema::permission::Effect::Ask));
    explore.permissions.push(rule("read", "*.env.*", oc_schema::permission::Effect::Ask));
    explore.permissions.push(rule("read", "*.env.example", oc_schema::permission::Effect::Allow));
    explore.permissions.push(rule("subagent", "*", oc_schema::permission::Effect::Deny));
    explore.permissions.push(rule("external_directory", "*", oc_schema::permission::Effect::Ask));
    explore.permissions.extend(globals.iter().cloned());
    agents.set(explore);

    // ref plugin/plan.ts:33-43 — the read-only Plan agent: question
    // allowed, edits denied everywhere EXCEPT the plan directory
    // (`~/.opencode/plan`), which is also the only external directory
    // allowed. The reminder halves (enter/leave text + per-request
    // reconciliation) live in `session::runner::plan`.
    let plan_directory = crate::session::runner::plan::plan_directory(home);
    // The transform updates an agent whose base is `Agent.Info.default`
    // (allow-all + the external-directory/env-file asks); the pushed
    // rules layer on top: question allowed, edits denied everywhere
    // except the plan directory.
    let mut plan = oc_schema::agent::Info::default_for(oc_schema::id::AgentId::parse("plan"));
    plan.name = oc_schema::id::AgentName::parse("Plan");
    plan.description = Some(
        "Read-only agent for exploring the codebase and planning work before implementation."
            .into(),
    );
    plan.mode = oc_schema::agent::Mode::Primary;
    plan.permissions.extend(globals.iter().cloned());
    plan.permissions.push(rule("question", "*", oc_schema::permission::Effect::Allow));
    plan.permissions.push(rule("edit", "*", oc_schema::permission::Effect::Deny));
    plan.permissions.push(rule(
        "edit",
        &format!("{}/*", plan_directory.display()),
        oc_schema::permission::Effect::Allow,
    ));
    plan.permissions.push(rule(
        "external_directory",
        &format!("{}/*", plan_directory.display()),
        oc_schema::permission::Effect::Allow,
    ));
    agents.set(plan);

    let mut compaction =
        agent_info("compaction", "Compaction", oc_schema::agent::Mode::Primary, true);
    compaction.permissions.extend(globals.iter().cloned());
    agents.set(compaction);
    // title/summary: the globals seed BEFORE the mutator's deny-all
    // (the ref update-seed order), so the trailing `* * deny` still
    // wins — these agents never read shell output.
    let mut title = agent_info("title", "Title", oc_schema::agent::Mode::Primary, true);
    title.system = Some(PROMPT_TITLE.to_string());
    title.permissions.extend(globals.iter().cloned());
    title.permissions.push(rule("*", "*", oc_schema::permission::Effect::Deny));
    agents.set(title);

    // ref plugin/agent.ts:142-148 — the hidden summary agent (deny-all).
    let mut summary = agent_info("summary", "Summary", oc_schema::agent::Mode::Primary, true);
    summary.system = Some(PROMPT_SUMMARY.to_string());
    summary.permissions.extend(globals.iter().cloned());
    summary.permissions.push(rule("*", "*", oc_schema::permission::Effect::Deny));
    agents.set(summary);
}

/// The native agent table as v2 `Agent.Info` JSON (builtins + config
/// markdown) — the plugin host's `HostState::agents` seed (the
/// flagship's `agent.transform` snapshots this table before deriving
/// its own). The wave-12 server boot calls this before starting the
/// host so `load.seed` carries the real native agents.
#[must_use]
pub fn native_agent_seed(
    documents: &[oc_schema::config::Document],
    home: &std::path::Path,
) -> Vec<serde_json::Value> {
    // G-265 — the same env-derived roots the live registry seeds with
    // (the plugin host's guests snapshot the identical table).
    let roots = oc_util::global_roots::resolve();
    let registry = Arc::new(crate::location::AgentRegistry::new());
    seed_builtin_agents(&registry, home, &roots);
    let mut editor = RegistryAgentEditor::new(Arc::clone(&registry), roots);
    crate::config::agent_md::transform(documents, home, &mut editor);
    if let Some(default) = editor.default.clone() {
        registry.set_default(Some(oc_schema::id::AgentId::parse(default)));
    }
    registry.list().into_iter().filter_map(|info| serde_json::to_value(&info).ok()).collect()
}

/// G-396 — every agent rides the `Agent.Editor.update` creation seed:
/// `current = {...defaults, permissions: [...defaults.permissions,
/// ...globalAllows]}` (ref agent.ts:76-83), so the base is the schema
/// baseline (`Agent.Info.default`, schema agent.ts:39-54: allow-all,
/// external_directory ask, env-file asks) — NOT an empty ruleset. The
/// four global allows are layered by the callers after this base.
fn agent_info(
    id: &str,
    name: &str,
    mode: oc_schema::agent::Mode,
    hidden: bool,
) -> oc_schema::agent::Info {
    let mut info = oc_schema::agent::Info::default_for(oc_schema::id::AgentId::parse(id));
    info.name = oc_schema::id::AgentName::parse(name);
    info.mode = mode;
    info.hidden = hidden;
    info
}

fn rule(
    action: &str,
    resource: &str,
    effect: oc_schema::permission::Effect,
) -> oc_schema::permission::Rule {
    oc_schema::permission::Rule {
        action: action.to_string(),
        resource: resource.to_string(),
        effect,
    }
}

/// The agent-markdown editor over the live registry (`AgentEditor` for
/// `AgentRegistry`).
struct RegistryAgentEditor<'a> {
    agents: Arc<crate::location::AgentRegistry>,
    default: Option<String>,
    /// G-265 — the four global `external_directory` allows appended to
    /// every NEWLY registered agent (ref agent.ts:80: `update` seeds
    /// `[...defaults.permissions, ...permissions]`).
    globals: oc_schema::permission::Ruleset,
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> RegistryAgentEditor<'a> {
    fn new(
        agents: Arc<crate::location::AgentRegistry>,
        roots: oc_util::global_roots::Roots,
    ) -> Self {
        Self {
            agents,
            default: None,
            globals: crate::file_access::default_agent_external_allows(&roots),
            _marker: std::marker::PhantomData,
        }
    }
}

impl crate::config::agent_md::AgentEditor for RegistryAgentEditor<'_> {
    fn ids(&self) -> Vec<String> {
        self.agents.list().into_iter().map(|info| info.id.0).collect()
    }

    fn get(&self, id: &str) -> Option<oc_schema::agent::Info> {
        self.agents.get(&oc_schema::id::AgentId::parse(id))
    }

    fn ensure(&mut self, id: &str, base_permissions: &oc_schema::permission::Ruleset) -> bool {
        let existing = self.get(id);
        if existing.is_some() {
            return true;
        }
        // G-396 — ref config/plugin/agent.ts:99-104 rides the same
        // `Agent.Editor.update` path: a brand-new agent seeds from
        // `Agent.Info.default` + the four global allows (agent.ts:76-83)
        // BEFORE the config's own permission pushes, so the baseline and
        // the global allows precede both the document-level and the
        // agent-level rules (findLast keeps them effective unless a
        // later rule deliberately overrides).
        let mut info = agent_info(id, id, oc_schema::agent::Mode::Primary, false);
        info.permissions.extend(self.globals.iter().cloned());
        info.permissions.extend(base_permissions.iter().cloned());
        self.agents.set(info);
        false
    }

    fn update(&mut self, id: &str, modify: &mut dyn FnMut(&mut oc_schema::agent::Info)) {
        self.agents.update(&oc_schema::id::AgentId::parse(id), modify);
    }

    fn remove(&mut self, id: &str) {
        self.agents.remove(&oc_schema::id::AgentId::parse(id));
    }

    fn set_default(&mut self, id: &str) {
        self.default = Some(id.to_string());
    }
}

// ===========================================================================
// Config → service adapters
// ===========================================================================

/// The config's MCP servers (latest document wins), keyed by name.
fn mcp_servers_from_config(
    loaded: &config::Loaded,
) -> BTreeMap<String, oc_schema::mcp::ServerConfig> {
    let mut servers = BTreeMap::new();
    // G-362b — document-level `mcp.timeout` defaults (v2
    // config/plugin/mcp.ts:44-59): `Object.assign({}, ...documents)'
    // folds every document's timeout in config order (later documents
    // win per field), then each server's entry is rebuilt with
    // `timeout: { ...timeout, ...server.timeout }` — a per-server field
    // beats the document default, unset fields inherit it.
    let mut timeout = oc_schema::mcp::TimeoutConfig::default();
    let mut timeout_configured = false;
    for entry in &loaded.entries {
        if let oc_schema::config::Entry::Document(document) = entry {
            if let Some(mcp) = &document.info.mcp {
                if let Some(document_timeout) = &mcp.timeout {
                    timeout_configured = true;
                    merge_timeout_fields(&mut timeout, document_timeout);
                }
                if let Some(configured) = &mcp.servers {
                    servers.extend(
                        configured.iter().map(|(name, config)| (name.clone(), config.clone())),
                    );
                }
            }
        }
    }
    if timeout_configured {
        for config in servers.values_mut() {
            // The ref spread `{...timeout, ...server.timeout}` is
            // per-variant (`ServerConfig` is the Local/Remote union).
            let (existing, merged) = match config {
                oc_schema::mcp::ServerConfig::Local(local) => {
                    let mut merged = timeout.clone();
                    if let Some(server_timeout) = &local.timeout {
                        merge_timeout_fields(&mut merged, server_timeout);
                    }
                    (&local.timeout, merged)
                }
                oc_schema::mcp::ServerConfig::Remote(remote) => {
                    let mut merged = timeout.clone();
                    if let Some(server_timeout) = &remote.timeout {
                        merge_timeout_fields(&mut merged, server_timeout);
                    }
                    (&remote.timeout, merged)
                }
            };
            // Only materialize the section when the merge produced a
            // value or the server already carried one — the ref's
            // spread over an empty document table leaves `{}`.
            if merged.startup.is_some()
                || merged.catalog.is_some()
                || merged.execution.is_some()
                || existing.is_some()
            {
                match config {
                    oc_schema::mcp::ServerConfig::Local(local) => local.timeout = Some(merged),
                    oc_schema::mcp::ServerConfig::Remote(remote) => remote.timeout = Some(merged),
                }
            }
        }
    }
    // The v2 `opencode.mcp.codemode.defaults` transform over the
    // config-sourced table (executor.sh / `executor mcp` ⇒ our Code
    // Mode off; PostHog ⇒ the `tools` header).
    crate::mcp::registry::apply_codemode_defaults(&mut servers);
    servers
}

/// G-362b — per-field timeout overlay (`{...onto, ...from}`): each
/// `Some` field of `from` overwrites `onto` (`Object.assign` semantics).
fn merge_timeout_fields(
    onto: &mut oc_schema::mcp::TimeoutConfig,
    from: &oc_schema::mcp::TimeoutConfig,
) {
    if from.startup.is_some() {
        onto.startup = from.startup;
    }
    if from.catalog.is_some() {
        onto.catalog = from.catalog;
    }
    if from.execution.is_some() {
        onto.execution = from.execution;
    }
}

/// The schema location ref for event stamping.
fn schema_location(location: &LocationRef) -> oc_schema::location::Ref {
    oc_schema::location::Ref {
        directory: oc_schema::common::AbsolutePath::parse(
            location.directory.to_string_lossy().into_owned(),
        ),
        workspace_id: location
            .workspace_id
            .as_ref()
            .and_then(|id| oc_schema::id::WorkspaceId::parse(id.clone()).ok()),
    }
}

/// The session/agent ruleset resolver over the session row + the agent
/// table (`Permission` step 1 inputs).
struct SessionRuleResolver {
    db: Database,
    agents: Arc<crate::location::AgentRegistry>,
}

#[async_trait::async_trait]
impl crate::permission::RuleResolver for SessionRuleResolver {
    async fn resolve(
        &self,
        session_id: &SessionId,
        agent: Option<&oc_schema::id::AgentId>,
    ) -> Result<
        (Option<oc_schema::permission::Ruleset>, Option<oc_schema::permission::Ruleset>),
        crate::permission::PermissionError,
    > {
        let id = session_id.as_str().to_string();
        let row = self
            .db
            .transaction(move |tx| crate::database::schema::SessionRow::get(tx, id))
            .await
            .map_err(|_| crate::permission::PermissionError::SessionNotFound(session_id.clone()))?
            .ok_or_else(|| {
                crate::permission::PermissionError::SessionNotFound(session_id.clone())
            })?;
        let session_rules = row
            .permission
            .as_deref()
            .and_then(|raw| serde_json::from_str::<oc_schema::permission::Ruleset>(raw).ok());
        // The agent ruleset: the explicit ask agent, else the session's
        // own agent, else the registry's selected default (v2 resolves
        // `session.agent ?? Agent.select(undefined)` — a missing agent is
        // NOT deny-all at the HTTP ask boundary).
        let agent_id = agent
            .cloned()
            .or_else(|| {
                row.agent.as_deref().map(|raw| oc_schema::id::AgentId::parse(raw.to_owned()))
            })
            .or_else(|| self.agents.selected_default().map(|info| info.id.clone()));
        let agent_rules = agent_id.and_then(|id| self.agents.get(&id)).map(|info| info.permissions);
        Ok((agent_rules, session_rules))
    }
}
