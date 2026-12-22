//! Headless runs: exact script bytes in, logical time and diagnostics out.
//!
//! A request is validated and parsed once into a [`Prepared`] run. Each seed then
//! starts a fresh world and VM, so seeds are independent and can run on any number
//! of worker threads. Each worker reuses the code its earlier seeds compiled.
use crate::{
    assets::{Catalogue, SourceBinding},
    board::{Goal, RESET_UNLOCKS, RunConfig},
    fxhash::FxHashSet,
    host::{OriginalCollation, OriginalFormat, Services},
    numeric::Duration,
    parse,
    runtime::{Execution, Progress},
    stock::Stock,
    streams::{Entropy, StreamFactory},
    surface::World,
    value::{Sharing, Value},
    vm::{CodeCache, Vm, fast},
};

/// Distinct sites a batch may ban before it leaves sharing off.
const MAX_SHARING_VIOLATIONS: u32 = 8;
/// Runs the fast engine may give up on before a batch that it never finished
/// a run of goes straight to the reference interpreter.
const MAX_FAST_ABORTS: u32 = 2;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::Read,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::Instant,
};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The SHA-256 of a request's JSON text, as `serde_json::to_vec` writes it,
/// without building the text.
pub fn request_digest(request: &Json) -> Result<String, String> {
    struct Hasher(Sha256);
    impl std::io::Write for Hasher {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = std::io::BufWriter::with_capacity(1 << 16, Hasher(Sha256::new()));
    serde_json::to_writer(&mut writer, request).map_err(|error| error.to_string())?;
    let hasher = writer.into_inner().map_err(|error| error.to_string())?;
    Ok(hex(&hasher.0.finalize()))
}

/// The hash of a request, which another thread may be making.
type RequestHash =
    LazyLock<Result<String, String>, Box<dyn FnOnce() -> Result<String, String> + Send>>;

/// The scripts of a request, as far as they are the same with any game data.
pub struct Scripts {
    sources: BTreeMap<String, Vec<u16>>,
    entry: Option<parse::Early>,
}
impl Scripts {
    pub fn read(entry: &str, modules: &[(String, String)]) -> Self {
        let texts = map_parallel(modules, |(_, text)| utf16(text));
        let names = modules.iter().map(|(name, _)| name.clone());
        let sources: BTreeMap<_, _> = names.zip(texts).collect();
        Self {
            entry: sources.get(entry).map(|text| parse::Early::parse(text)),
            sources,
        }
    }
}
fn utf16(text: &str) -> Vec<u16> {
    if text.is_ascii() {
        text.bytes().map(u16::from).collect()
    } else {
        text.encode_utf16().collect()
    }
}

/// A thread for parsing or running scripts, whose code and values can be
/// nested as deeply as they like. Stack that is never used takes no memory.
pub fn roomy_thread() -> thread::Builder {
    thread::Builder::new().stack_size(256 << 20)
}

/// Applies `map` to each item on up to eight threads, keeping their order.
/// Small inputs stay on the calling thread.
pub fn map_parallel<T: Sync, R: Send>(items: &[T], map: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(8)
        .min(items.len() / 8);
    if threads <= 1 {
        return items.iter().map(map).collect();
    }
    let map = &map;
    thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(items.len().div_ceil(threads))
            .map(|part| {
                roomy_thread()
                    .spawn_scoped(scope, move || part.iter().map(map).collect::<Vec<_>>())
                    .expect("a thread")
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    })
}

/// Starts hashing the engine binary on another thread, so a report that
/// needs the hash later does not wait for it.
pub fn prefetch_engine_hash() {
    thread::spawn(|| {
        let _ = engine_sha256();
    });
}

fn engine_sha256() -> Result<String, String> {
    static HASH: OnceLock<Result<String, String>> = OnceLock::new();
    HASH.get_or_init(|| {
        let path = std::env::current_exe().map_err(|error| error.to_string())?;
        file_digest(&path).map_err(|error| error.to_string())
    })
    .clone()
}

/// Reads the file in pieces, as memory for all of it takes long to get.
fn file_digest(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut piece = vec![0; 1 << 18];
    loop {
        match file.read(&mut piece) {
            Ok(0) => return Ok(hex(&hasher.finalize())),
            Ok(length) => hasher.update(&piece[..length]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn strings(value: &Json, label: &str) -> Result<Vec<String>, String> {
    value
        .as_array()
        .ok_or_else(|| format!("{label} must be a string array"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{label} contains a non-string"))
        })
        .collect()
}

fn amount(value: &Json) -> Result<f64, String> {
    if let Some(text) = value.as_str() {
        let bits = text
            .strip_prefix("$f64:")
            .ok_or("numeric text must use $f64: followed by 16 hex digits")?;
        if bits.len() != 16 {
            return Err("binary64 input must contain 16 hex digits".into());
        }
        let bits = u64::from_str_radix(bits, 16).map_err(|error| error.to_string())?;
        Ok(Value::canonical(f64::from_bits(bits)))
    } else {
        value.as_f64().ok_or_else(|| "invalid numeric input".into())
    }
}

fn position(source: &[u16], start: i32, end: i32) -> Json {
    let start = (start.max(0) as usize).min(source.len());
    let end = (end.max(start as i32) as usize).min(source.len());
    let line = source[..start].iter().filter(|unit| **unit == 10).count() + 1;
    let line_start = source[..start]
        .iter()
        .rposition(|unit| *unit == 10)
        .map_or(0, |index| index + 1);
    let line_end = source[start..]
        .iter()
        .position(|unit| *unit == 10)
        .map_or(source.len(), |index| index + start);
    json!({"start_utf16":start,"end_utf16":end,"line":line,"column_utf16":start-line_start+1,"source_line":String::from_utf16_lossy(&source[line_start..line_end])})
}

/// Where each seed's entropy comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EntropyMode {
    /// Operating-system entropy, as in the game. Repeating a seed can give a
    /// different world and time.
    #[default]
    Native,
    /// A surrogate entropy stream derived from the seed. The same seed always
    /// builds the same world, which makes A/B comparisons and engine regression
    /// checks exact. It is not a prediction of the game's own entropy.
    Repeatable,
}

impl EntropyMode {
    pub fn name(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Repeatable => "repeatable",
        }
    }
}

/// Reads and verifies an extracted asset bundle.
pub fn load_bundle(assets: &Path, binding: &Path) -> Result<Arc<Catalogue>, String> {
    let read = |path| std::fs::read(path).map_err(|error: std::io::Error| error.to_string());
    let binding = source_binding(&read(binding)?)?;
    verify(read(assets)?, &binding)
}
/// The same for the texts of its files.
pub fn load_texts(assets: Vec<u8>, binding: &[u8]) -> Result<Arc<Catalogue>, String> {
    verify(assets, &source_binding(binding)?)
}
fn verify(assets: Vec<u8>, binding: &SourceBinding) -> Result<Arc<Catalogue>, String> {
    Catalogue::from_vec(assets, binding)
        .map(Arc::new)
        .map_err(|error| error.to_string())
}
fn source_binding(text: &[u8]) -> Result<SourceBinding, String> {
    let binding: Json = serde_json::from_slice(text).map_err(|error| error.to_string())?;
    Ok(SourceBinding {
        asset_sha256: binding["asset_sha256"]
            .as_str()
            .ok_or("missing asset hash")?
            .into(),
        unity_version: binding["unity_version"]
            .as_str()
            .ok_or("missing Unity version")?
            .into(),
        game_hashes: serde_json::from_value(binding["game_hashes"].clone())
            .map_err(|error| error.to_string())?,
    })
}

pub fn execute(assets: &Path, binding: &Path, request_path: &Path) -> Result<Json, String> {
    let request = std::fs::read(request_path).map_err(|error| error.to_string())?;
    execute_bytes(assets, binding, &request, EntropyMode::Native)
}

/// Runs one seed. A parse error in the entry module is reported as a result.
pub fn execute_bytes(
    assets: &Path,
    binding: &Path,
    request: &[u8],
    entropy: EntropyMode,
) -> Result<Json, String> {
    let began = Instant::now();
    let catalogue = load_bundle(assets, binding)?;
    run_once(&Prepared::prepare(catalogue, request)?, entropy, began)
}

/// Runs the request's own seed. `began` is when its preparation began.
pub fn run_once(
    preparation: &Preparation,
    entropy: EntropyMode,
    began: Instant,
) -> Result<Json, String> {
    let prepared = match preparation {
        Preparation::Ready(prepared) => prepared,
        Preparation::ParseError(report) => return Ok(report.clone()),
    };
    let mut result = prepared.run_seed_since(
        prepared.seed,
        entropy,
        began,
        &mut CodeCache::default(),
        &|ending: &Ending| ending.report(),
    )?;
    prepared.attach_provenance(&mut result)?;
    Ok(result)
}

pub fn batch(assets: &Path, binding: &Path, request: &Path, count: u32) -> Result<Json, String> {
    batch_with_workers(assets, binding, request, count, 1)
}

pub fn batch_with_workers(
    assets: &Path,
    binding: &Path,
    request: &Path,
    count: u32,
    workers: usize,
) -> Result<Json, String> {
    let request = std::fs::read(request).map_err(|error| error.to_string())?;
    batch_bytes(assets, binding, &request, count, workers)
}

/// Strict leaderboard batch: every seed must finish, meet the goal and end with
/// one drone. The first failing seed aborts the batch with an error.
pub fn batch_bytes(
    assets: &Path,
    binding: &Path,
    request: &[u8],
    count: u32,
    workers: usize,
) -> Result<Json, String> {
    if count == 0 || workers == 0 {
        return Err("batch count and worker count must be positive".into());
    }
    let began = Instant::now();
    let catalogue = load_bundle(assets, binding)?;
    let prepared = match Prepared::prepare(catalogue, request)? {
        Preparation::Ready(prepared) => prepared,
        Preparation::ParseError(report) => {
            let error = &report["error"];
            return Err(format!(
                "entry parse error {} at line {}",
                error["key"], error["location"]["line"]
            ));
        }
    };
    let board = prepared
        .leaderboard()
        .ok_or("seed batches require a leaderboard scenario")?
        .to_owned();
    let workers = worker_count(workers, count);
    let first = prepared.seed;
    let last = last_seed(first, count)?;
    let rows = Mutex::new(vec![None; count as usize]);
    let failure: Mutex<Option<(i32, String)>> = Mutex::new(None);
    let stop = AtomicBool::new(false);
    run_seeds(
        &prepared,
        first,
        count,
        workers,
        EntropyMode::Native,
        &stop,
        |ending: &Ending| ending.report(),
        |seed, row| {
            let outcome = row.and_then(|row| {
                if passed(&row, true) {
                    Ok(row)
                } else {
                    Err(format!(
                        "seed {seed} failed: {} (goal={}, drones={}, error={})",
                        row["status"], row["goal_met"], row["final_drones"], row["error"]
                    ))
                }
            });
            match outcome {
                Ok(row) => rows.lock().unwrap()[(seed - first) as usize] = Some(row),
                Err(error) => {
                    let mut failure = failure.lock().unwrap();
                    if failure.as_ref().is_none_or(|(prior, _)| seed < *prior) {
                        *failure = Some((seed, error));
                    }
                    stop.store(true, Ordering::Relaxed);
                }
            }
        },
    );
    if let Some((_, error)) = failure.into_inner().unwrap() {
        return Err(error);
    }
    let runs: Vec<Json> = rows.into_inner().unwrap().into_iter().flatten().collect();
    let mut result = json!({
        "schema": "tfwr-rust-batch-v1",
        "mode": "normal",
        "rng_policies": false,
        "entry": prepared.entry,
        "leaderboard": board,
        "first_seed": first,
        "last_seed": last,
        "completed": runs.len(),
        "workers": workers,
        "runs": runs,
        "wall_seconds": began.elapsed().as_secs_f64(),
    });
    prepared.attach_provenance(&mut result)?;
    Ok(result)
}

/// Clamps a requested worker count to the batch size and available CPUs.
pub fn worker_count(requested: usize, count: u32) -> usize {
    let available = thread::available_parallelism().map_or(1, |count| count.get());
    requested.max(1).min(count.max(1) as usize).min(available)
}

pub fn last_seed(first: i32, count: u32) -> Result<i32, String> {
    if count == 0 {
        return Err("seed count must be positive".into());
    }
    first
        .checked_add(i32::try_from(count - 1).map_err(|_| "batch exceeds int32 seeds")?)
        .ok_or_else(|| "batch exceeds int32 seeds".into())
}

/// True when a run finished, reached its goal (for leaderboards) and ended with
/// one drone, i.e. it would count as a completed attempt.
pub fn passed(row: &Json, leaderboard: bool) -> bool {
    row["status"] == "finished"
        && (!leaderboard || (row["goal_met"] == true && row["final_drones"] == 1))
}

/// Runs `count` consecutive seeds from `first` on up to `workers` threads.
/// Workers take the next unstarted seed, so uneven run times stay balanced.
/// `keep` takes what is needed of a seed, and `sink` receives that as soon as
/// it is ready, in completion order. Setting `stop` prevents further seeds from
/// starting.
#[allow(clippy::too_many_arguments)]
pub fn run_seeds<Row>(
    prepared: &Prepared,
    first: i32,
    count: u32,
    workers: usize,
    entropy: EntropyMode,
    stop: &AtomicBool,
    keep: impl Fn(&Ending) -> Row + Sync,
    sink: impl Fn(i32, Result<Row, String>) + Sync,
) {
    schedule(
        first,
        count,
        workers,
        stop,
        CodeCache::default,
        |cache, seed| {
            let started = Instant::now();
            sink(
                seed,
                prepared.run_seed_since(seed, entropy, started, cache, &keep),
            );
        },
    );
}

/// Calls `job` once per seed in `first..first + count`, handing the next
/// unstarted seed to whichever worker is free, until done or `stop` is set.
/// Each worker passes its own `state` to every job it runs.
fn schedule<State>(
    first: i32,
    count: u32,
    workers: usize,
    stop: &AtomicBool,
    state: impl Fn() -> State + Sync,
    job: impl Fn(&mut State, i32) + Sync,
) {
    let next = AtomicU64::new(0);
    let count = u64::from(count);
    let work = || {
        let mut state = state();
        while !stop.load(Ordering::Relaxed) {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= count {
                break;
            }
            job(&mut state, (i64::from(first) + index as i64) as i32);
        }
    };
    if workers <= 1 {
        work();
        return;
    }
    thread::scope(|scope| {
        for _ in 0..workers {
            roomy_thread().spawn_scoped(scope, work).expect("a thread");
        }
    });
}

/// Result of preparing a request.
pub enum Preparation {
    Ready(Box<Prepared>),
    /// The entry module did not parse. The report has the error location.
    ParseError(Json),
}

/// A validated request whose entry module has been parsed and whose workspace
/// has been compiled. It can run any number of seeds concurrently.
pub struct Prepared {
    catalogue: Arc<Catalogue>,
    sources: Arc<BTreeMap<String, Vec<u16>>>,
    environment: Arc<crate::ast::Environment>,
    program: Arc<crate::ast::Program>,
    aot_result: Option<Arc<crate::aot::AotResult>>,
    workspace: Arc<[String]>,
    config: RunConfig,
    globals: Option<serde_json::Map<String, Json>>,
    leaderboard: Option<String>,
    entry: String,
    seed: i32,
    maximum: Duration,
    patience: Option<Arc<Patience>>,
    hashes: BTreeMap<String, String>,
    compiler: Json,
    /// None if reports do not say what they are from.
    request_sha256: Option<Arc<RequestHash>>,
    /// Allocation sites that a run wrote after sharing their objects, learnt
    /// by every worker's seeds together, and how many runs were repeated.
    sharing: Mutex<(FxHashSet<u32>, u32)>,
    /// Runs the fast engine gave up on. Any finished run clears it.
    fast_aborts: AtomicU32,
    /// What the fast engine may do out of order, as runs so far allow.
    freedom: Mutex<fast::Freedom>,
}

/// When to abandon a seed that would run on, even in a loop that takes no
/// time. Unlike the request's limit it does not end a seed at an exact time,
/// and costs nothing.
pub struct Patience {
    /// Set to abandon every seed.
    pub stop: Arc<AtomicBool>,
    /// The simulated time a seed may take, in nanoseconds.
    pub time_ns: i64,
    /// How many lines a seed may print.
    pub lines: usize,
    /// How many of them its report has.
    pub reported: usize,
}
impl Patience {
    /// Whether a seed ends here. Asked about now and then.
    pub(crate) fn ends(&self, now: Duration, lines: usize) -> bool {
        now.0 > self.time_ns || lines > self.lines || self.stop.load(Ordering::Relaxed)
    }
}

/// Which interpreter runs a seed. Results never depend on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// The fast engine, then the reference if it gives up.
    Automatic,
    /// The fast engine or nothing.
    Fast,
    Reference,
    /// The reference with a real copy of everything that drones get from each
    /// other. The slowest, with the least that could go wrong.
    Plain,
}

/// One attempt at a seed.
enum Attempt<Row> {
    Done(Row),
    /// A shared object from this allocation site was written to.
    Shared(u32),
    /// The fast engine gave up.
    Aborted,
    /// The fast engine must not take more freedom than this.
    Overtaken(fast::Freedom),
}

/// How a seed ended.
pub struct Ending<'a> {
    prepared: &'a Prepared,
    entropy: EntropyMode,
    pub seed: i32,
    pub status: &'static str,
    /// Null, or the key of the script's error and where it was.
    pub error: Json,
    world: &'a World,
    pub operations: f64,
    output: &'a [Vec<u16>],
    events: u64,
    /// Seconds that it took.
    initialization: f64,
    execution: f64,
}
impl Ending<'_> {
    pub fn simulated_ns(&self) -> i64 {
        self.world.clock.now.0
    }
    pub fn goal_met(&self) -> bool {
        self.status == "finished" && self.prepared.config.goal.met(self.world)
    }
    pub fn final_drones(&self) -> usize {
        self.world.drones.iter().flatten().count()
    }
    /// The lines that the script printed, without those over the most to report.
    pub fn output(&self) -> &[Vec<u16>] {
        let patience = self.prepared.patience.as_ref();
        let lines = patience.map_or(usize::MAX, |patience| patience.reported);
        &self.output[..self.output.len().min(lines)]
    }
    /// The same as `passed` for the report.
    pub fn passed(&self, leaderboard: bool) -> bool {
        self.status == "finished" && (!leaderboard || (self.goal_met() && self.final_drones() == 1))
    }
    /// All of it.
    pub fn report(&self) -> Json {
        let prepared = self.prepared;
        let output = self.output();
        let items: BTreeMap<_, _> = prepared
            .catalogue
            .items
            .iter()
            .map(|definition| {
                let value = self.world.stock.items[definition.id];
                let bits = format!("{:016x}", value.to_bits());
                (
                    definition.name.clone(),
                    json!({"value": value, "bits": bits}),
                )
            })
            .collect();
        let goal = &prepared.config.goal;
        json!({
            "schema": "tfwr-rust-result-v1",
            "status": self.status,
            "error": self.error,
            "mode": "normal",
            "rng_policies": false,
            "entropy": self.entropy.name(),
            "entry": prepared.entry,
            "seed": self.seed,
            "leaderboard": prepared.leaderboard,
            "simulated_ns": self.simulated_ns(),
            "simulated_seconds": self.world.clock.now.seconds(),
            "global_operations": self.operations,
            "global_operations_bits": format!("{:016x}", self.operations.to_bits()),
            "used_power": self.world.used_power,
            "goal_met": self.goal_met(),
            "goal_type": match goal {
                Goal::Simulation => "simulation",
                Goal::Reset(_) => "reset",
                Goal::Resources(_) => "resources",
            },
            "items": items,
            "output": output.iter().map(|units| String::from_utf16_lossy(units)).collect::<Vec<_>>(),
            "output_utf16_units": output,
            "events": self.events,
            "timing": {
                "initialization_wall_seconds": self.initialization,
                "execution_wall_seconds": self.execution,
            },
            "final_drones": self.final_drones(),
        })
    }
}

/// Environment overrides for diagnosis: `TFWR_ENGINE=reference` leaves the fast
/// engine out, `plain` also makes all copies real, and `trace` prints why the
/// fast engine gave up.
fn engine_option(name: &str) -> bool {
    static OPTION: OnceLock<Option<String>> = OnceLock::new();
    OPTION
        .get_or_init(|| std::env::var("TFWR_ENGINE").ok())
        .as_deref()
        == Some(name)
}

fn known(hash: String) -> Option<Arc<RequestHash>> {
    Some(Arc::new(LazyLock::new(Box::new(|| Ok(hash)))))
}

impl Prepared {
    pub fn prepare(catalogue: Arc<Catalogue>, request_bytes: &[u8]) -> Result<Preparation, String> {
        let request: Json =
            serde_json::from_slice(request_bytes).map_err(|error| error.to_string())?;
        thread::scope(|scope| {
            let hash = scope.spawn(|| digest(request_bytes));
            let hash = || hash.join().unwrap();
            Self::prepare_with(catalogue, &request, None, || Ok(known(hash())))
        })
    }

    /// `prepare` for a request value. Its hash is the hash of the text
    /// `serde_json::to_vec` writes for it, which parses back to the same
    /// value (numbers keep their text and maps their order).
    pub fn prepare_value(catalogue: Arc<Catalogue>, request: &Json) -> Result<Preparation, String> {
        thread::scope(|scope| {
            let hash = scope.spawn(|| request_digest(request));
            let hash = || hash.join().unwrap();
            Self::prepare_with(catalogue, request, None, || Ok(known(hash()?)))
        })
    }

    /// `prepare_value` for a request with a manifest of these scripts. The
    /// hash is made while the request runs, or never without `provenance`:
    /// then reports do not have what `attach_provenance` adds.
    pub fn prepare_scripts(
        catalogue: Arc<Catalogue>,
        request: &Arc<Json>,
        scripts: Scripts,
        provenance: bool,
    ) -> Result<Preparation, String> {
        let hash = provenance.then(|| {
            let hashed = Arc::clone(request);
            let hash: Arc<RequestHash> =
                Arc::new(LazyLock::new(Box::new(move || request_digest(&hashed))));
            let made = Arc::clone(&hash);
            thread::spawn(move || {
                let _ = LazyLock::force(&made);
            });
            hash
        });
        Self::prepare_with(catalogue, request, Some(scripts), || Ok(hash))
    }

    fn prepare_with(
        catalogue: Arc<Catalogue>,
        request: &Json,
        scripts: Option<Scripts>,
        request_sha256: impl FnOnce() -> Result<Option<Arc<RequestHash>>, String>,
    ) -> Result<Preparation, String> {
        if request["schema"] != "tfwr-rust-run-v1"
            || request["mode"] != "normal"
            || request["rng_policies"] != false
        {
            return Err("expected tfwr-rust-run-v1, normal mode, RNG policies off".into());
        }
        let entry = request["entry"].as_str().ok_or("missing entry module")?;
        let compiler = &request["compiler_manifest"];
        if compiler["mode"] != "normal"
            || compiler["entry"] != entry
            || compiler["rng_references"]
                .as_array()
                .is_none_or(|references| !references.is_empty())
        {
            return Err(
                "a matching normal-mode compiler manifest with no RNG helpers is required".into(),
            );
        }
        let own = scripts.is_some();
        let (mut sources, early) =
            scripts.map_or_else(Default::default, |scripts| (scripts.sources, scripts.entry));
        let mut hashes = BTreeMap::new();
        let modules: Vec<_> = request["sources"]
            .as_object()
            .ok_or("sources must map module names to emitted text")?
            .iter()
            .collect();
        // Each module is checked and converted on its own; the first failure
        // in module order is the one reported.
        let checked = map_parallel(&modules, |&(name, source)| {
            let source = source.as_str().ok_or("module source must be text")?;
            let listed = compiler["modules"][name]["output_sha256"].as_str();
            if own && let Some(hash) = listed {
                return Ok((hash.to_owned(), None));
            }
            let hash = digest(source.as_bytes());
            if listed != Some(&hash) {
                return Err(format!(
                    "emitted source hash differs from compiler manifest: {name}"
                ));
            }
            Ok((hash, Some(utf16(source))))
        });
        for (&(name, _), result) in modules.iter().zip(checked) {
            let (hash, units) = result?;
            hashes.insert(name.clone(), hash);
            if let Some(units) = units {
                sources.insert(name.clone(), units);
            }
        }
        if sources.len()
            != compiler["modules"]
                .as_object()
                .ok_or("compiler modules missing")?
                .len()
        {
            return Err("compiler module set differs from supplied sources".into());
        }
        let request_sha256 = request_sha256()?;
        let sources = Arc::new(sources);
        let source = sources.get(entry).ok_or("entry module not supplied")?;
        let environment = Arc::new(catalogue.parser_environment());
        let program = match early {
            Some(early) => early.finish(source, &environment),
            None => parse::parse(source, &environment),
        };
        let program = match program.and_then(|program| {
            parse::validate(&program)?;
            Ok(program)
        }) {
            Ok(program) => Arc::new(program),
            Err(error) => {
                let mut report = json!({
                    "schema": "tfwr-rust-result-v1",
                    "status": "parse_error",
                    "error": {"key": error.key, "module": entry, "location": position(source, error.start, error.end)},
                    "simulated_ns": 0,
                    "mode": "normal",
                    "rng_policies": false,
                });
                let Some(request_sha256) = request_sha256 else {
                    return Ok(Preparation::ParseError(report));
                };
                report["sources_sha256"] = json!(hashes);
                report["request_sha256"] = json!(LazyLock::force(&request_sha256).clone()?);
                report["engine_sha256"] = json!(engine_sha256()?);
                report["compiler_manifest"] = compiler.clone();
                report["game_sha256"] = json!(catalogue.binding.game_hashes);
                report["asset_sha256"] = json!(catalogue.binding.asset_sha256);
                report["standalone"] = json!(true);
                report["native_game_validation"] = json!(false);
                report["engine_parity"] = json!("development");
                return Ok(Preparation::ParseError(report));
            }
        };
        let seed = request["seed"]
            .as_i64()
            .and_then(|seed| i32::try_from(seed).ok())
            .ok_or("seed must be an int32")?;
        if seed < 0 {
            return Err("runs require an explicit nonnegative seed".into());
        }
        let dlcs = match request.get("installed_dlcs") {
            None => 0,
            Some(value) => value
                .as_u64()
                .ok_or("installed_dlcs must be an unsigned integer")?,
        };
        if dlcs > 1 {
            return Err("unsupported DLC mask".into());
        }
        let hats = if request["achievement_hats"].is_null() {
            vec![]
        } else {
            strings(&request["achievement_hats"], "achievement_hats")?
        };
        let maximum = match request.get("max_simulated_ns") {
            None => i64::MAX,
            Some(value) => value
                .as_i64()
                .filter(|value| *value >= 0)
                .ok_or("max_simulated_ns must be a nonnegative int64")?,
        };
        let leaderboard = request
            .get("leaderboard")
            .map(|value| value.as_str().ok_or("leaderboard must be a string"))
            .transpose()?
            .map(str::to_owned);
        let config = if let Some(board) = &leaderboard {
            RunConfig::leaderboard(&catalogue, board, dlcs as u32, &hats)
                .map_err(|error| error.to_string())?
        } else {
            let mut items = Stock::empty(catalogue.items.len());
            for (name, value) in request["items"]
                .as_object()
                .ok_or("simulation requires an item object")?
            {
                items.items[catalogue.item_id(name).map_err(|error| error.to_string())?] =
                    amount(value)?;
            }
            let mut unlocks: Vec<String> =
                RESET_UNLOCKS.iter().map(|name| (*name).into()).collect();
            unlocks.extend(strings(&request["unlocks"], "unlocks")?);
            RunConfig::simulation(&catalogue, unlocks, items, dlcs as u32, seed, &hats)
                .map_err(|error| error.to_string())?
        };
        let order = if request["workspace_order"].is_null() {
            let mut names: Vec<_> = request["sources"]
                .as_object()
                .unwrap()
                .keys()
                .filter(|name| name.as_str() != entry)
                .cloned()
                .collect();
            names.push(entry.into());
            names
        } else {
            strings(&request["workspace_order"], "workspace_order")?
        };
        let workspace = Vm::prepare_workspace(
            &sources,
            order,
            request["workspace_processors"].as_u64().unwrap_or(16) as usize,
        )
        .map_err(|error| format!("workspace: {error:?}"))?;
        let globals = match request.get("globals") {
            None | Some(Json::Null) => None,
            Some(globals) => Some(
                globals
                    .as_object()
                    .ok_or("globals must be an object")?
                    .clone(),
            ),
        };
        // Pure scripts have no RNG or world reads, so one native AOT run
        // serves every seed in the batch.
        let aot_result = if crate::aot::env_enabled() && globals.is_none() && maximum == i64::MAX {
            crate::aot::compile_pure(&program, catalogue.current_game_rules)
                .and_then(|compiled| compiled.run())
                .map(Arc::new)
        } else {
            None
        };
        Ok(Preparation::Ready(Box::new(Self {
            catalogue,
            sources,
            environment,
            program,
            aot_result,
            workspace,
            config,
            globals,
            leaderboard,
            entry: entry.to_owned(),
            seed,
            maximum: Duration(maximum),
            patience: None,
            hashes,
            compiler: compiler.clone(),
            request_sha256,
            sharing: Mutex::default(),
            fast_aborts: AtomicU32::new(0),
            freedom: Mutex::new(fast::Freedom::FULL),
        })))
    }

    /// Abandons seeds that run on. They end with status `simulation_limit`.
    pub fn set_patience(&mut self, patience: Patience) {
        self.patience = Some(Arc::new(patience));
    }

    pub fn leaderboard(&self) -> Option<&str> {
        self.leaderboard.as_deref()
    }

    pub fn entry(&self) -> &str {
        &self.entry
    }

    /// The seed named in the request.
    pub fn seed(&self) -> i32 {
        self.seed
    }

    pub fn run_seed(&self, seed: i32, entropy: EntropyMode) -> Result<Json, String> {
        self.run_seed_cached(seed, entropy, &mut CodeCache::default())
    }

    /// Runs a seed, reusing code that earlier runs with `cache` parsed and
    /// compiled. Results are identical to a run with a fresh cache.
    pub fn run_seed_cached(
        &self,
        seed: i32,
        entropy: EntropyMode,
        cache: &mut CodeCache,
    ) -> Result<Json, String> {
        self.run_seed_since(seed, entropy, Instant::now(), cache, &|ending: &Ending| {
            ending.report()
        })
    }

    /// Adds source, request, engine and game hashes to a report.
    pub fn attach_provenance(&self, result: &mut Json) -> Result<(), String> {
        let Some(request_sha256) = &self.request_sha256 else {
            return Ok(());
        };
        result["sources_sha256"] = json!(self.hashes);
        result["compiler_manifest"] = self.compiler.clone();
        result["request_sha256"] = json!(LazyLock::force(request_sha256).clone()?);
        result["engine_sha256"] = json!(engine_sha256()?);
        result["game_sha256"] = json!(self.catalogue.binding.game_hashes);
        result["asset_sha256"] = json!(self.catalogue.binding.asset_sha256);
        result["standalone"] = json!(true);
        result["native_game_validation"] = json!(false);
        result["engine_parity"] = json!("development");
        Ok(())
    }

    /// Runs a seed with optimistic sharing (see `value::Sharing`). A run that
    /// writes to a shared object is discarded and the seed runs again, with
    /// the same entropy, without sharing; its result is then the only one.
    fn run_seed_since<Row>(
        &self,
        seed: i32,
        entropy: EntropyMode,
        started: Instant,
        cache: &mut CodeCache,
        keep: &impl Fn(&Ending) -> Row,
    ) -> Result<Row, String> {
        let engine = if engine_option("reference") {
            Engine::Reference
        } else if engine_option("plain") {
            Engine::Plain
        } else {
            Engine::Automatic
        };
        self.run_seed_on(engine, seed, entropy, started, cache, None, keep)?
            .ok_or_else(|| "no engine ran the seed".into())
    }

    /// Runs a seed on one engine and returns its report with a snapshot of the
    /// final world, or None when the fast engine gave up. Engine tests compare
    /// these.
    pub fn inspect_seed(
        &self,
        engine: Engine,
        seed: i32,
        cache: &mut CodeCache,
    ) -> Result<Option<(Json, Json)>, String> {
        let mut world = Json::Null;
        let entropy = EntropyMode::Repeatable;
        let row = self.run_seed_on(
            engine,
            seed,
            entropy,
            Instant::now(),
            cache,
            Some(&mut world),
            &|ending: &Ending| ending.report(),
        )?;
        Ok(row.map(|row| (row, world)))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_seed_on<Row>(
        &self,
        engine: Engine,
        seed: i32,
        entropy: EntropyMode,
        started: Instant,
        cache: &mut CodeCache,
        mut inspect: Option<&mut Json>,
        keep: &impl Fn(&Ending) -> Row,
    ) -> Result<Option<Row>, String> {
        let key = match entropy {
            EntropyMode::Native => Some(Entropy::native_key().map_err(|error| error.to_string())?),
            EntropyMode::Repeatable => None,
        };
        let source = || match key {
            Some(key) => Entropy::native_keyed(key),
            None => Entropy::seeded(seed),
        };
        let mut fast = matches!(engine, Engine::Automatic | Engine::Fast)
            && self.aot_result.is_none()
            && self.globals.is_none()
            && (engine == Engine::Fast
                || self.fast_aborts.load(Ordering::Relaxed) < MAX_FAST_ABORTS);
        // A violated run stops at the write; the seed runs again with the
        // site banned. Each attempt bans a new site, so after enough distinct
        // sites, sharing is not worth retrying for this script.
        loop {
            let sharing = {
                let sharing = self.sharing.lock().unwrap();
                (sharing.1 < MAX_SHARING_VIOLATIONS && engine != Engine::Plain)
                    .then(|| Sharing::new(sharing.0.clone()))
            };
            let inspect = inspect.as_deref_mut();
            let attempt = if fast {
                self.attempt_fast(
                    seed,
                    entropy,
                    source(),
                    sharing,
                    started,
                    cache,
                    inspect,
                    keep,
                )?
            } else if engine == Engine::Fast {
                return Ok(None);
            } else {
                self.attempt(
                    seed,
                    entropy,
                    source(),
                    sharing,
                    started,
                    cache,
                    inspect,
                    keep,
                )?
            };
            match attempt {
                Attempt::Done(row) => {
                    if fast {
                        self.fast_aborts.store(0, Ordering::Relaxed);
                    }
                    return Ok(Some(row));
                }
                Attempt::Overtaken(freedom) => {
                    let mut allowed = self.freedom.lock().unwrap();
                    *allowed = allowed.and(freedom);
                }
                Attempt::Aborted => {
                    self.fast_aborts.fetch_add(1, Ordering::Relaxed);
                    fast = false;
                }
                Attempt::Shared(site) => {
                    if engine_option("trace") {
                        eprintln!("seed {seed}: a shared object was written: site {site}");
                    }
                    let mut sharing = self.sharing.lock().unwrap();
                    // Workers that find the same site together count it once.
                    if sharing.0.insert(site) {
                        sharing.1 += 1;
                    }
                }
            }
        }
    }

    /// The seed's world, and a VM with its sources but no code.
    fn begin(
        &self,
        seed: i32,
        source: Entropy,
        sharing: Option<Sharing>,
        cache: &mut CodeCache,
    ) -> Result<(World, Vm), String> {
        let mut factory = StreamFactory::new(source);
        let mut world = self
            .config
            .create_world_for_seed(
                seed,
                Arc::clone(&self.catalogue),
                Arc::new(crate::exact_math::FmaMath),
                &mut factory,
                None,
            )
            .map_err(|error| error.to_string())?;
        if self.maximum.0 == i64::MAX {
            world.set_unbounded_goal(true);
        }
        let mut vm =
            Vm::with_shared_environment(Arc::clone(&self.sources), Arc::clone(&self.environment));
        vm.adopt_cache(std::mem::take(cache));
        if let Some(sharing) = sharing {
            vm.heap.enable_sharing(sharing);
        }
        Ok((world, vm))
    }

    fn services(&self) -> Services {
        Services::new(
            Arc::clone(&self.catalogue),
            Box::new(OriginalCollation {
                culture: crate::case::Culture::EnGb,
            }),
            Box::new(OriginalFormat),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn attempt_fast<Row>(
        &self,
        seed: i32,
        entropy: EntropyMode,
        source: Entropy,
        sharing: Option<Sharing>,
        started: Instant,
        cache: &mut CodeCache,
        inspect: Option<&mut Json>,
        keep: &impl Fn(&Ending) -> Row,
    ) -> Result<Attempt<Row>, String> {
        let (world, vm) = self.begin(seed, source, sharing, cache)?;
        let freedom = *self.freedom.lock().unwrap();
        let services = self.services();
        let engine = fast::Engine::new(world, vm, services, &self.entry, &self.program, freedom);
        let initialized = Instant::now();
        let run = engine.and_then(|mut engine| {
            engine.patience.clone_from(&self.patience);
            let end = engine.run(self.maximum)?;
            Ok((engine, end))
        });
        let (mut engine, (progress, events)) = match run {
            Ok(run) => run,
            Err(fast::Abort::Overtaken(allowed)) if allowed != freedom => {
                if engine_option("trace") {
                    eprintln!("seed {seed}: a drone ran too far ahead: {allowed:?}");
                }
                return Ok(Attempt::Overtaken(allowed));
            }
            Err(reason) => {
                if engine_option("trace") {
                    eprintln!("seed {seed}: the fast engine gave up: {reason:?}");
                }
                return Ok(Attempt::Aborted);
            }
        };
        let execution = initialized.elapsed().as_secs_f64();
        if let Some(sharing) = engine.vm.heap.take_sharing() {
            // Later seeds need not find these sites out again.
            let mut known = self.sharing.lock().unwrap();
            if sharing.banned.len() > known.0.len() {
                known.0.extend(sharing.banned);
            }
        }
        let row = keep(&Ending {
            prepared: self,
            entropy,
            seed,
            status: if progress == Progress::Finished {
                "finished"
            } else {
                "simulation_limit"
            },
            error: Json::Null,
            world: &engine.world,
            operations: engine.global_ops(),
            output: &engine.host.output,
            events,
            initialization: (initialized - started).as_secs_f64(),
            execution,
        });
        if let Some(inspect) = inspect {
            *inspect = crate::verify_world::snapshot(&engine.world);
        }
        *cache = engine.vm.take_cache();
        Ok(Attempt::Done(row))
    }

    #[allow(clippy::too_many_arguments)]
    fn attempt<Row>(
        &self,
        seed: i32,
        entropy: EntropyMode,
        source: Entropy,
        sharing: Option<Sharing>,
        started: Instant,
        cache: &mut CodeCache,
        inspect: Option<&mut Json>,
        keep: &impl Fn(&Ending) -> Row,
    ) -> Result<Attempt<Row>, String> {
        let (world, mut vm) = self.begin(seed, source, sharing, cache)?;
        vm.use_prepared_workspace(Arc::clone(&self.workspace));
        vm.insert_shared_program(&self.entry, Arc::clone(&self.program));
        let mut execution = Execution::new(world, vm, &self.entry)?;
        execution.patience.clone_from(&self.patience);
        let mut host = self.services();
        if let Some(globals) = &self.globals {
            execution
                .initialize_globals(globals, &host)
                .map_err(|error| format!("initial globals: {error:?}"))?;
        }
        let initialized = Instant::now();
        let (progress, events) = if let Some(aot_result) = &self.aot_result {
            for line in &aot_result.output {
                host.output.push(line.encode_utf16().collect());
            }
            execution.advance_pure_ops(aot_result.ops, self.maximum)?
        } else {
            let mut events = 0_u64;
            let progress = loop {
                let progress = execution.advance(self.maximum, &mut host)?;
                events = events.wrapping_add(1);
                if !matches!(progress, Progress::Timer | Progress::Execution)
                    || execution.vm.heap.sharing_violated()
                {
                    break progress;
                }
            };
            (progress, events)
        };
        let elapsed = initialized.elapsed().as_secs_f64();
        if let Some(site) = execution
            .vm
            .heap
            .take_sharing()
            .and_then(|sharing| sharing.violation)
        {
            *cache = execution.vm.take_cache();
            return Ok(Attempt::Shared(site));
        }
        let row = keep(&Ending {
            prepared: self,
            entropy,
            seed,
            status: match progress {
                Progress::Finished => "finished",
                Progress::Goal => "simulation_limit",
                Progress::Deadlocked => "deadlocked",
                Progress::Paused => "runtime_error",
                Progress::Fault => "native_runtime_fault",
                _ => unreachable!(),
            },
            error: failure(&execution),
            world: &execution.world,
            operations: execution.global_ops,
            output: &host.output,
            events,
            initialization: (initialized - started).as_secs_f64(),
            execution: elapsed,
        });
        if let Some(inspect) = inspect {
            *inspect = crate::verify_world::snapshot(&execution.world);
        }
        *cache = execution.vm.take_cache();
        Ok(Attempt::Done(row))
    }
}

fn failure(execution: &Execution) -> Json {
    let Some(error) = execution
        .failure
        .as_ref()
        .or(execution.native_fault.as_ref())
    else {
        return Json::Null;
    };
    let vm = &execution.vm;
    let location = error.location.map(|location| {
        let code = &vm.codes[location.module as usize];
        let node = &code.program.nodes[location.node];
        let start = if error.start >= 0 {
            error.start
        } else {
            node.start
        };
        let end = if error.end >= 0 { error.end } else { node.end };
        json!({"module": &*code.name, "position": position(&vm.sources[&*code.name], start, end)})
    });
    let stack: Vec<_> = execution
        .states()
        .get(error.drone)
        .and_then(Option::as_ref)
        .into_iter()
        .flat_map(|state| &state.active.calls)
        .filter_map(|scope| vm.scopes[*scope as usize].function)
        .map(|location| {
            let code = &vm.codes[location.module as usize];
            let name = code.program.function_name(location.node);
            json!({"module": &*code.name, "function": name})
        })
        .collect();
    json!({"key": error.key, "drone": error.drone, "location": location, "stack": stack})
}

#[cfg(test)]
mod tests {
    use super::{last_seed, schedule};
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn schedule_runs_every_seed_once_up_to_the_int32_endpoint() {
        let start = i32::MAX - 9;
        for workers in [1, 4] {
            let seen = Mutex::new(vec![]);
            schedule(
                start,
                10,
                workers,
                &AtomicBool::new(false),
                || (),
                |_, seed| seen.lock().unwrap().push(seed),
            );
            let mut seen = seen.into_inner().unwrap();
            seen.sort();
            assert_eq!(seen, (start..=i32::MAX).collect::<Vec<_>>());
        }
        assert_eq!(last_seed(start, 10).unwrap(), i32::MAX);
        assert!(last_seed(start, 11).is_err());
    }

    #[test]
    fn schedule_stops_starting_seeds_after_stop() {
        let stop = AtomicBool::new(false);
        let seen = Mutex::new(vec![]);
        schedule(
            1,
            100,
            1,
            &stop,
            || (),
            |_, seed| {
                seen.lock().unwrap().push(seed);
                if seed == 3 {
                    stop.store(true, Ordering::Relaxed);
                }
            },
        );
        assert_eq!(seen.into_inner().unwrap(), vec![1, 2, 3]);
    }
}
