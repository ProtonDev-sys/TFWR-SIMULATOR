//! Single-threaded interactive host for the exact script engine.
//! See SAVE_FORMAT.md for persistence guarantees and native import limitations.
#[cfg(feature = "ordinary-farm")]
mod child;
#[cfg(feature = "ordinary-farm")]
pub(crate) mod events;
mod persistence;
mod prepared;
mod progress;
pub use prepared::PreparedWorkspace;
mod view;

pub use view::{
    CellView, CompanionView, DroneView, EntityView, ErrorView, SourcePosition, StackFrame, Status,
    View,
};

use crate::{
    assets::{Catalogue, SourceBinding},
    board::{Goal, RESET_UNLOCKS, RunConfig},
    host::{OriginalCollation, OriginalFormat, Services},
    numeric::Duration as SimDuration,
    parse,
    runtime::{Execution, Progress},
    stock::Stock,
    streams::{Entropy, StreamFactory},
    surface::World,
    vm::Vm,
    world::Size,
};
use serde_json::{Value as Json, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub enum Scenario {
    Sandbox {
        unlocks: Vec<(String, i32)>,
        items: Vec<(String, f64)>,
        world_size: Option<i32>,
    },
    Leaderboard {
        name: String,
        seed: Option<i32>,
    },
    /// A disposable native simulate() child. Unlock strings are already resolved
    /// by the caller using the game's GetUnlockStrings semantics.
    Simulate {
        unlocks: Vec<String>,
        items: BTreeMap<String, f64>,
        seed: i32,
        globals: serde_json::Map<String, Json>,
    },
    /// Start one ordinary farm at the same boundary as native slot setup.
    Ordinary {
        unlocks: Vec<String>,
        items: BTreeMap<String, f64>,
        seed: i32,
    },
    ImportSave {
        directory: PathBuf,
    },
    Load {
        path: PathBuf,
    },
}

#[derive(Clone, Debug)]
pub struct LiveConfig {
    pub assets: PathBuf,
    pub binding: PathBuf,
    pub scenario: Scenario,
}

pub struct LiveGame {
    catalogue: Arc<Catalogue>,
    world: Option<World>,
    execution: Option<Execution>,
    host: Services,
    sources: BTreeMap<String, String>,
    status: Status,
    error: Option<ErrorView>,
    goal: Goal,
    warnings: Vec<String>,
    // Simulation saves replay engine calls from the exact initial configuration.
    initial: Json,
    journal: Vec<Json>,
    replaying: bool,
    // Retain a renderable snapshot even if a fatal host/entropy failure consumes
    // the world during Execution construction. Such a game must be recreated.
    unavailable_view: Option<View>,
    simulation_globals: Option<serde_json::Map<String, Json>>,
    #[cfg(feature = "ordinary-farm")]
    child: Option<(Box<LiveGame>, f64)>,
    prepared: Option<Arc<PreparedWorkspace>>,
}

impl LiveGame {
    /// Host-only series transition. Called once after completion, never exposed
    /// to scripts or used to inspect future gameplay randomness.
    pub fn next_leaderboard_seed(&mut self) -> Result<i32, String> {
        if self.status != Status::Finished {
            return Err("series seed requires completed execution".into());
        }
        self.execution
            .as_mut()
            .map(|execution| &mut execution.world)
            .or(self.world.as_mut())
            .ok_or("world unavailable")?
            .random
            .next_leaderboard_seed()
            .map_err(|error| error.to_string())
    }

    pub fn new(config: LiveConfig) -> Result<Self, String> {
        Self::new_with_dlcs(config, 0)
    }

    /// DLC mask: 0 = base game, 1 = Mining. Imports also infer Mining from unlocks.
    pub fn new_with_dlcs(config: LiveConfig, installed_dlcs: u32) -> Result<Self, String> {
        Self::new_with_hats(config, installed_dlcs, &[])
    }

    /// The live game supplies the parent farm's earned hats on leaderboard entry.
    pub fn new_with_hats(
        config: LiveConfig,
        installed_dlcs: u32,
        achievement_hats: &[String],
    ) -> Result<Self, String> {
        let catalogue = Self::read_catalogue(&config.assets, &config.binding)?;
        Self::from_catalogue(config, catalogue, installed_dlcs, achievement_hats)
    }

    fn read_catalogue(asset_path: &Path, binding_path: &Path) -> Result<Arc<Catalogue>, String> {
        let binding = persistence::read_json(binding_path)?;
        let binding = SourceBinding {
            asset_sha256: binding["asset_sha256"]
                .as_str()
                .ok_or("missing asset hash")?
                .into(),
            unity_version: binding["unity_version"]
                .as_str()
                .ok_or("missing Unity version")?
                .into(),
            game_hashes: serde_json::from_value(binding["game_hashes"].clone())
                .map_err(|e| e.to_string())?,
        };
        Catalogue::load(asset_path, &binding)
            .map(Arc::new)
            .map_err(|e| e.to_string())
    }

    fn from_catalogue(
        config: LiveConfig,
        catalogue: Arc<Catalogue>,
        installed_dlcs: u32,
        achievement_hats: &[String],
    ) -> Result<Self, String> {
        if installed_dlcs > 1 {
            return Err("unsupported DLC mask".into());
        }
        if let Scenario::Load { path } = &config.scenario {
            return Self::load(catalogue, path);
        }
        let mut sources = BTreeMap::new();
        let mut warnings = vec![];
        let mut simulation_globals = None;
        let mut run = match &config.scenario {
            Scenario::Sandbox {
                unlocks,
                items,
                world_size,
            } => Self::sandbox(&catalogue, unlocks, items, *world_size)?,
            Scenario::Leaderboard { name, seed } => {
                if seed.is_some_and(|seed| seed < 0) {
                    return Err("seed must be nonnegative or None".into());
                }
                let mut run =
                    RunConfig::leaderboard(&catalogue, name, installed_dlcs, achievement_hats)
                        .map_err(|e| e.to_string())?;
                run.requested_seed = seed.unwrap_or(-1);
                run
            }
            Scenario::Simulate {
                unlocks,
                items,
                seed,
                ..
            }
            | Scenario::Ordinary {
                unlocks,
                items,
                seed,
            } => {
                let mut stock = Stock::empty(catalogue.items.len());
                for (name, amount) in items {
                    if !amount.is_finite() || *amount < 0.0 {
                        return Err(format!("invalid simulation item amount: {name}"));
                    }
                    stock.items[catalogue.item_id(name).map_err(|e| e.to_string())?] = *amount;
                }
                let mut run = RunConfig::simulation(
                    &catalogue,
                    unlocks.clone(),
                    stock,
                    installed_dlcs,
                    *seed,
                    if matches!(&config.scenario, Scenario::Ordinary { .. }) {
                        &[]
                    } else {
                        achievement_hats
                    },
                )
                .map_err(|e| e.to_string())?;
                if let Scenario::Simulate { globals, .. } = &config.scenario {
                    simulation_globals = Some(globals.clone());
                } else {
                    run.world.leaderboard_type = crate::assets::LeaderboardType::None;
                }
                run
            }
            Scenario::ImportSave { directory } => {
                let imported = persistence::import(&catalogue, directory)?;
                sources = imported.sources;
                warnings = imported.warnings;
                imported.run
            }
            Scenario::Load { .. } => unreachable!(),
        };
        if !matches!(config.scenario, Scenario::Leaderboard { .. }) {
            run.world.installed_dlcs |= installed_dlcs;
        }
        let mut game = Self::construct(catalogue, run, None)?;
        #[cfg(feature = "ordinary-farm")]
        if matches!(config.scenario, Scenario::Ordinary { .. }) {
            game.world.as_mut().unwrap().accepts_child_simulations = true;
        }
        game.sources = sources;
        game.warnings = warnings;
        game.simulation_globals = simulation_globals;
        Ok(game)
    }

    fn sandbox(
        catalogue: &Catalogue,
        unlocks: &[(String, i32)],
        items: &[(String, f64)],
        size: Option<i32>,
    ) -> Result<RunConfig, String> {
        let mut names: Vec<String> = RESET_UNLOCKS.iter().map(|name| (*name).into()).collect();
        for (name, level) in unlocks {
            if *level < 0 {
                return Err(format!("negative unlock level: {name}"));
            }
            if *level > 0 {
                names.push(if *level == 1 {
                    name.clone()
                } else {
                    format!("{name}_{level}")
                });
            }
        }
        let mut stock = Stock::empty(catalogue.items.len());
        for (name, amount) in items {
            if !amount.is_finite() || *amount < 0.0 {
                return Err(format!("invalid item amount: {name}"));
            }
            stock.items[catalogue.item_id(name).map_err(|e| e.to_string())?] = *amount;
        }
        let mut run = RunConfig::simulation(catalogue, names, stock, 0, -1, &[])
            .map_err(|e| e.to_string())?;
        if let Some(size) = size {
            if !(1..=32).contains(&size) {
                return Err("world_size must be 1..=32".into());
            }
            run.world.world_size = Some(Size {
                width: size,
                height: size,
            });
        }
        Ok(run)
    }

    fn construct(
        catalogue: Arc<Catalogue>,
        run: RunConfig,
        resolved_seed: Option<i32>,
    ) -> Result<Self, String> {
        let world = run
            .create_world(
                catalogue.clone(),
                Arc::new(crate::exact_math::FmaMath),
                &mut StreamFactory::new(Entropy::native()),
                resolved_seed,
            )
            .map_err(|e| e.to_string())?;
        let initial = json!({
            "unlocks":run.world.unlocks,"items":run.world.items.iter().map(|v| format!("{:016x}", v.to_bits())).collect::<Vec<_>>(),
            "installed_dlcs":run.world.installed_dlcs,
            "world_size":run.world.world_size.map(|size| [size.width, size.height]),
            "seed":world.random.resolved_primary_seed,
        });
        Ok(Self {
            host: Services::new(
                catalogue.clone(),
                Box::new(OriginalCollation {
                    culture: crate::case::Culture::EnGb,
                }),
                Box::new(OriginalFormat),
            ),
            catalogue,
            world: Some(world),
            execution: None,
            sources: BTreeMap::new(),
            status: Status::Idle,
            error: None,
            goal: run.goal,
            warnings: vec![],
            initial,
            journal: vec![],
            replaying: false,
            unavailable_view: None,
            simulation_globals: None,
            #[cfg(feature = "ordinary-farm")]
            child: None,
            prepared: None,
        })
    }

    pub fn set_sources(&mut self, files: BTreeMap<String, String>) {
        self.prepared = None;
        self.sources = files;
    }
    pub fn sources(&self) -> &BTreeMap<String, String> {
        self.prepared
            .as_ref()
            .map_or(&self.sources, |workspace| &workspace.text)
    }
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
    pub fn status(&self) -> Status {
        self.status.clone()
    }

    /// Changes to the workspace take effect on the next start, including imports.
    /// Entry and import keys are module names without the .py extension.
    pub fn start(&mut self, entry: &str) -> Result<(), String> {
        if self.status == Status::Running {
            return Err("a script is already running; stop it first".into());
        }
        let environment = self.catalogue.parser_environment();
        let owned;
        let source = if let Some(workspace) = &self.prepared {
            workspace
                .utf16
                .get(entry)
                .ok_or("entry module not supplied")?
                .as_slice()
        } else {
            owned = self
                .sources
                .get(entry)
                .ok_or("entry module not supplied")?
                .encode_utf16()
                .collect::<Vec<_>>();
            &owned
        };
        let result = if let Some(workspace) = &self.prepared {
            workspace.entry(entry, source, &environment)
        } else {
            prepared::parse_entry(source, &environment)
        };
        let program = match result {
            Ok(program) => program,
            Err(error) => {
                self.error = Some(ErrorView {
                    key: error.key,
                    module: Some(entry.into()),
                    position: Some(view::position(source, error.start, error.end)),
                    drone: None,
                    stack: vec![],
                });
                self.status = Status::Error;
                return Err(self.error.as_ref().unwrap().key.clone());
            }
        };
        self.start_parsed(entry, program, environment)
    }

    fn start_parsed(
        &mut self,
        entry: &str,
        program: Arc<crate::ast::Program>,
        environment: crate::ast::Environment,
    ) -> Result<(), String> {
        let sources = if let Some(workspace) = &self.prepared {
            Arc::clone(&workspace.utf16)
        } else {
            Arc::new(
                self.sources
                    .iter()
                    .map(|(name, text)| (name.clone(), text.encode_utf16().collect()))
                    .collect(),
            )
        };
        let mut vm = Vm::with_sources(sources, environment);
        let mut order: Vec<_> = vm
            .sources
            .keys()
            .filter(|name| name.as_str() != entry)
            .cloned()
            .collect();
        order.push(entry.into());
        vm.configure_workspace(order, 16)
            .map_err(|e| format!("workspace: {e:?}"))?;
        vm.insert_shared_program(entry, program);
        // VM parse/start above uses exactly the batch setup. Recover the idle world
        // first so a previous failed script never leaves the engine clock paused.
        self.release_execution()?;
        self.unavailable_view = Some(self.view());
        let world = self
            .world
            .take()
            .ok_or("engine initialization failed; create a new LiveGame")?;
        let execution = Execution::new(world, vm, entry).and_then(|mut execution| {
            if let Some(globals) = &self.simulation_globals {
                execution
                    .initialize_globals(globals, &self.host)
                    .map_err(|error| format!("initial globals: {error:?}"))?;
            }
            Ok(execution)
        });
        // Execution::new can fail only after taking ownership of the world. Keep
        // this host terminal on such a failure, rather than silently resetting it.
        match execution {
            Ok(execution) => {
                self.execution = Some(execution);
                self.unavailable_view = None;
            }
            Err(error) => {
                self.error = Some(ErrorView::message(&error));
                self.status = Status::Error;
                return Err(error);
            }
        }
        self.error = None;
        self.status = Status::Running;
        if self.records_history() {
            self.journal
                .push(json!({"start":entry,"sources":self.sources}));
        }
        Ok(())
    }

    fn release_execution(&mut self) -> Result<(), String> {
        #[cfg(feature = "ordinary-farm")]
        {
            self.host.controller_events.cancel_leaderboard_start();
            if self.child.take().is_some() {
                self.host
                    .controller_events
                    .emit(|| json!({"kind":"child_cancelled"}), true);
            }
        }
        if let Some(mut execution) = self.execution.take() {
            let result = if !execution.stopped {
                execution
                    .world
                    .finish_execution()
                    .map_err(|e| e.to_string())
            } else {
                Ok(())
            };
            self.world = Some(execution.world);
            result?;
        }
        if self.world.is_none() {
            return Err("engine initialization failed; create a new LiveGame".into());
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Err(error) = self.release_execution() {
            self.error = Some(ErrorView::message(error));
            self.status = Status::Error;
        } else {
            self.status = Status::Idle;
            self.error = None;
        }
        self.record(json!({"stop":true}));
    }

    /// An ordinary host can supply its exact idle horizon. Each call services
    /// at most one wall budget and reports whether all timers due through that
    /// horizon have fired, including multiple timers at the same nanosecond.
    pub fn advance_ordinary_idle(&mut self, goal: i64, budget: Duration) -> Result<bool, String> {
        if self.status != Status::Idle
            || self.world().leaderboard_type != crate::assets::LeaderboardType::None
        {
            return Err("idle advancement requires a stopped ordinary farm".into());
        }
        if goal < self.world().clock.now.0 {
            return Err("idle horizon is behind the farm clock".into());
        }
        let began = Instant::now();
        while began.elapsed() < budget {
            if !self.step(goal) {
                if let Some(error) = &self.error {
                    return Err(error.key.clone());
                }
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The budget is checked between engine scheduler calls, which are atomic.
    /// Zero/negative/NaN scale or zero budget does no work. Idle farms also grow.
    pub fn advance(&mut self, real: Duration, scale: f64, wall_budget: Duration) -> Status {
        #[cfg(feature = "ordinary-farm")]
        if self.host.controller_events.waiting() {
            return self.status();
        }
        if scale.is_nan()
            || scale <= 0.0
            || wall_budget.is_zero()
            || matches!(self.status, Status::Error | Status::Finished)
        {
            return self.status();
        }
        #[cfg(feature = "ordinary-farm")]
        if self.child.is_some() {
            return self.advance_child(real, scale, wall_budget);
        }
        let now = self.world().clock.now.0;
        let delta = real.as_secs_f64() * scale * 1e9;
        let goal = if scale == f64::INFINITY {
            i64::MAX
        } else {
            now.saturating_add(delta.min(i64::MAX as f64) as i64)
        };
        if goal <= now {
            return self.status();
        }
        let began = Instant::now();
        while began.elapsed() < wall_budget {
            #[cfg(feature = "ordinary-farm")]
            if self.host.controller_events.waiting() {
                break;
            }
            if !self.step(goal) || self.world().clock.now.0 >= goal {
                break;
            }
        }
        self.status()
    }

    fn step(&mut self, goal: i64) -> bool {
        let progress = if self.status == Status::Running {
            self.execution
                .as_mut()
                .unwrap()
                .advance(SimDuration(goal), &mut self.host)
        } else {
            self.world
                .as_mut()
                .or_else(|| self.execution.as_mut().map(|e| &mut e.world))
                .expect("live world")
                .advance(SimDuration(goal), None, false)
                .map(|advance| match advance {
                    crate::surface::Advance::Timer => Progress::Timer,
                    crate::surface::Advance::Paused => Progress::Paused,
                    _ => Progress::Goal,
                })
                .map_err(|e| e.to_string())
        };
        self.record_step(goal);
        match progress {
            Ok(Progress::Timer | Progress::Execution) => {
                #[cfg(feature = "ordinary-farm")]
                if let Some(call) = self
                    .execution
                    .as_mut()
                    .and_then(|e| e.world.pending_simulation.take())
                {
                    if let Err(error) = self.start_child(*call) {
                        self.status = Status::Error;
                        self.error = Some(ErrorView::message(error));
                    }
                    return false;
                }
                true
            }
            Ok(Progress::Goal) => false,
            Ok(Progress::Finished) => {
                self.status = Status::Finished;
                false
            }
            Ok(progress) => {
                self.error = self
                    .execution
                    .as_ref()
                    .and_then(ErrorView::runtime)
                    .or_else(|| Some(ErrorView::message(format!("{progress:?}"))));
                self.status = Status::Error;
                false
            }
            Err(error) => {
                self.error = Some(ErrorView::message(error));
                self.status = Status::Error;
                false
            }
        }
    }

    fn world(&self) -> &World {
        self.execution
            .as_ref()
            .map_or_else(|| self.world.as_ref().expect("live world"), |e| &e.world)
    }

    /// Borrow the existing grid for presentation. Rendering must never generate
    /// a chunk: generation advances the simulation's random streams.
    pub fn render_terrain(&self) -> Option<&crate::underground::Terrain> {
        #[cfg(feature = "ordinary-farm")]
        if let Some((child, _)) = &self.child {
            return child.render_terrain();
        }
        let world = self
            .execution
            .as_ref()
            .map(|e| &e.world)
            .or(self.world.as_ref())?;
        (world.unlocks.installed_dlcs() & 1 != 0).then_some(&world.underground)
    }

    pub fn view(&self) -> View {
        #[cfg(feature = "ordinary-farm")]
        if let Some((child, _)) = &self.child {
            return child.view();
        }
        if let Some(view) = &self.unavailable_view {
            let mut view = view.clone();
            view.executing = false;
            view.error = self.error.clone();
            return view;
        }
        view::snapshot(
            self.world(),
            &self.status,
            self.error.clone(),
            self.status == Status::Finished
                && self.world().leaderboard_type != crate::assets::LeaderboardType::None
                && self.goal.met(self.world()),
        )
    }

    /// Output remains in native UTF-16 until drained (no per-frame history copy).
    pub fn drain_output(&mut self) -> Vec<String> {
        self.drain_output_utf16()
            .iter()
            .map(|units| String::from_utf16_lossy(units))
            .collect()
    }

    pub fn drain_output_utf16(&mut self) -> Vec<Vec<u16>> {
        std::mem::take(&mut self.host.output)
    }

    fn records_history(&self) -> bool {
        !self.replaying
            && self.simulation_globals.is_none()
            && self.unavailable_view.is_none()
            && self.world().leaderboard_type != crate::assets::LeaderboardType::None
            && self.world().random.mode == crate::streams::StreamMode::Simulation
    }
    fn record(&mut self, event: Json) {
        if self.records_history() {
            self.journal.push(event);
        }
    }
    fn record_step(&mut self, goal: i64) {
        if !self.records_history() {
            return;
        }
        if let Some(last) = self.journal.last_mut()
            && last["goal"].as_i64() == Some(goal)
        {
            last["count"] = json!(last["count"].as_u64().unwrap() + 1);
        } else {
            self.journal.push(json!({"goal":goal,"count":1}));
        }
    }
}
