use crate::extract::{Bundle, digest};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufWriter, IsTerminal, Write},
    mem::ManuallyDrop,
    path::{Path, PathBuf},
    process::ExitCode,
    slice::Iter,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tfwr_sim::{assets::Catalogue, run};

const HELP: &str = "\
Simulate scripts from The Farmer Was Replaced without the game.
\nUsage:
  tfwr-sim                 Open the web UI (as does double-clicking the program).
  tfwr-sim script.py [options]
  tfwr-sim ui [--port N] [--no-open] [asset options]
  tfwr-sim extract [--game-root PATH] [--assets-dir PATH]
  tfwr-sim list <leaderboards|items|unlocks>
\nRun options:
  --leaderboard NAME       Use a leaderboard's offline start and goal.
  --simulation FILE        Read starting items, unlocks, globals, and hats from JSON.
  --seed N                 Set the game seed, or the first seed of a batch (default: 1).
  --count N                Run N consecutive seeds and summarise them.
  --jobs N                 Batch worker threads (default: all logical CPUs).
  --fail-fast              Stop a batch at the first failing seed.
  --csv FILE               Write one row per seed to a CSV file.
  --repeatable             Derive each world's entropy from its seed, so reruns
                           and A/B comparisons see identical worlds. The game
                           itself uses OS entropy; this does not predict it.
  --aot                    Compile eligible pure-compute scripts to native code.
  --mining-dlc             Run with the Mining DLC (auto-enabled for DLC leaderboards).
  --module PATH            Add a script from another directory (repeatable).
  --no-siblings            Include only the entry and explicit modules.
  --max-simulated-ns N     Limit simulated time in nanoseconds.
  --json                   Print the full result as JSON.
\nAsset options:
  --game-root PATH         Read data from this Steam installation.
  --assets-dir PATH        Use a specific local asset bundle directory.
\n  --help                   Show this help.
  --version                Show the version.";

#[derive(Default)]
pub(crate) struct AssetOptions {
    directory: Option<PathBuf>,
    game_root: Option<PathBuf>,
}

impl AssetOptions {
    pub(crate) fn assign(
        &mut self,
        flag: &str,
        iter: &mut Iter<'_, String>,
    ) -> Result<bool, String> {
        let place = match flag {
            "--assets-dir" => &mut self.directory,
            "--game-root" => &mut self.game_root,
            _ => return Ok(false),
        };
        *place = Some(argument(flag, iter)?.into());
        Ok(true)
    }

    fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self::default();
        let mut iter = args.iter();
        while let Some(flag) = iter.next() {
            if !options.assign(flag, &mut iter)? {
                return Err(format!("unknown option {flag}. See --help."));
            }
        }
        Ok(options)
    }

    pub(crate) fn open(&self) -> Result<Bundle, String> {
        Bundle::open(self.directory.as_deref(), self.game_root.as_deref())
    }

    fn load(&self) -> Result<Arc<Catalogue>, String> {
        Bundle::load(self.directory.as_deref(), self.game_root.as_deref())
    }
}

#[derive(Default)]
struct Options {
    assets: AssetOptions,
    entry: Option<PathBuf>,
    modules: Vec<PathBuf>,
    no_siblings: bool,
    json: bool,
    seed: Option<i32>,
    count: Option<u32>,
    jobs: Option<usize>,
    leaderboard: Option<String>,
    simulation: Option<PathBuf>,
    mining: bool,
    maximum: Option<i64>,
    fail_fast: bool,
    repeatable: bool,
    csv: Option<PathBuf>,
}

pub(crate) fn dispatch(args: &[String]) -> ExitCode {
    if args.is_empty() {
        // Started with no arguments, as by double-clicking: open the web UI.
        // Keep the console open on failure so the message can be read.
        return crate::ui::command(&[]).unwrap_or_else(|error| {
            eprintln!("tfwr-sim: {error}");
            eprintln!("Press Enter to close.");
            let _ = std::io::stdin().read_line(&mut String::new());
            ExitCode::FAILURE
        });
    }
    if args
        .iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if args == ["--version"] {
        println!("tfwr-sim {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let result = match args[0].as_str() {
        "extract" => extract_command(&args[1..]),
        "ui" => crate::ui::command(&args[1..]),
        "list" => list_command(&args[1..]),
        _ => Options::parse(args).and_then(Options::execute),
    };
    result.unwrap_or_else(|error| {
        eprintln!("tfwr-sim: {error}");
        ExitCode::FAILURE
    })
}

pub(crate) fn argument<'a>(flag: &str, iter: &mut Iter<'a, String>) -> Result<&'a str, String> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn numeric<T: std::str::FromStr>(flag: &str, iter: &mut Iter<'_, String>) -> Result<T, String> {
    let value = argument(flag, iter)?;
    value
        .parse()
        .map_err(|_| format!("invalid value for {flag}: {value}"))
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut result = Self::default();
        let mut iter = args.iter();
        while let Some(flag) = iter.next() {
            if result.assets.assign(flag, &mut iter)? {
                continue;
            }
            match flag.as_str() {
                "--json" => result.json = true,
                "--no-siblings" => result.no_siblings = true,
                "--mining-dlc" => result.mining = true,
                "--fail-fast" => result.fail_fast = true,
                "--repeatable" => result.repeatable = true,
                "--aot" => tfwr_sim::aot::enable(),
                "--csv" => result.csv = Some(argument(flag, &mut iter)?.into()),
                "--module" => result.modules.push(argument(flag, &mut iter)?.into()),
                "--simulation" => result.simulation = Some(argument(flag, &mut iter)?.into()),
                "--leaderboard" => result.leaderboard = Some(argument(flag, &mut iter)?.into()),
                "--seed" => result.seed = Some(numeric(flag, &mut iter)?),
                "--count" => result.count = Some(numeric(flag, &mut iter)?),
                "--jobs" => result.jobs = Some(numeric(flag, &mut iter)?),
                "--max-simulated-ns" => result.maximum = Some(numeric(flag, &mut iter)?),
                "--" => {
                    result.set_entry(argument("script path", &mut iter)?)?;
                    if iter.next().is_some() {
                        return Err("expected one script after --".into());
                    }
                }
                flag if flag.starts_with('-') => {
                    return Err(format!("unknown option {flag}. See --help."));
                }
                path => result.set_entry(path)?,
            }
        }
        if result.entry.is_none() {
            return Err("pass a script file, for example tfwr-sim examples/hello.py".into());
        }
        if result.leaderboard.is_some() && result.simulation.is_some() {
            return Err("choose either --simulation or --leaderboard".into());
        }
        let seed = result.seed.unwrap_or(1);
        if seed < 0 || result.maximum.is_some_and(|limit| limit < 0) {
            return Err("--seed and --max-simulated-ns must be nonnegative".into());
        }
        if let Some(count) = result.count
            && (count == 0 || u64::from(count) + seed as u64 > (1 << 31))
        {
            return Err("--count requires a positive seed range within int32".into());
        }
        let batch = result.count.is_some();
        if !batch && (result.jobs.is_some() || result.fail_fast || result.csv.is_some()) {
            return Err("--jobs, --fail-fast and --csv require --count".into());
        }
        if result.jobs == Some(0) {
            return Err("--jobs must be positive".into());
        }
        Ok(result)
    }

    fn set_entry(&mut self, path: &str) -> Result<(), String> {
        if self.entry.is_some() {
            return Err("pass one entry script. Add extra modules using --module".into());
        }
        self.entry = Some(path.into());
        Ok(())
    }

    /// The request, its scripts, and the time it took to parse them.
    fn request(&self) -> Result<(Value, run::Scripts, Duration), String> {
        let path = self.entry.as_deref().ok_or("pass an entry script")?;
        let entry = script_name(path)?;
        let sources = read_sources(path, &self.modules, !self.no_siblings)?;
        let settings = self.simulation.as_deref().map(read_json).transpose()?;
        let began = Instant::now();
        let scripts = run::Scripts::read(entry, &sources);
        let parsing = began.elapsed();
        let request = build_request(
            &RunSettings {
                leaderboard: self.leaderboard.as_deref(),
                simulation: settings.as_ref(),
                seed: self.seed.unwrap_or(1),
                mining: self.mining,
                maximum: self.maximum,
            },
            entry,
            sources,
        )?;
        Ok((request, scripts, parsing))
    }

    fn entropy(&self) -> run::EntropyMode {
        if self.repeatable {
            run::EntropyMode::Repeatable
        } else {
            run::EntropyMode::Native
        }
    }

    fn execute(self) -> Result<ExitCode, String> {
        // The game data loads while the scripts are read and parsed. A
        // request error still comes first.
        let (request, catalogue) = std::thread::scope(|scope| {
            let catalogue = scope.spawn(|| self.assets.load());
            if self.json {
                run::prefetch_engine_hash();
            }
            let request = self.request();
            (request, catalogue.join().unwrap())
        });
        // Large values live until the process ends, which is sooner than
        // freeing them.
        let (mut request, scripts, parsing) = request?;
        let catalogue = catalogue?;
        if !self.mining
            && let Some(board) = self.leaderboard.as_deref()
            && let Some(def) = catalogue.boards.get(board)
            && def.dlc.mask() != 0
        {
            request["installed_dlcs"] = json!(def.dlc.mask());
        }
        // As if they were parsed now: the reported time to begin a run does
        // not have the wait for the game data in it.
        let now = Instant::now();
        let began = now.checked_sub(parsing).unwrap_or(now);
        let request = ManuallyDrop::new(Arc::new(request));
        // Only the full report says what it is from.
        let prepared = run::Prepared::prepare_scripts(catalogue, &request, scripts, self.json)?;
        let prepared = ManuallyDrop::new(prepared);
        if let Some(count) = self.count {
            return self.execute_batch(&prepared, count, began);
        }
        let report = ManuallyDrop::new(run::run_once(&prepared, self.entropy(), began)?);
        let completed = report["status"] == "finished"
            && (self.leaderboard.is_none() || report["goal_met"] == true);
        let code = if completed {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
        if self.json {
            return Ok(crate::write_report(&report, code));
        }
        print_report(&report);
        Ok(code)
    }

    fn execute_batch(
        &self,
        prepared: &run::Preparation,
        count: u32,
        began: Instant,
    ) -> Result<ExitCode, String> {
        let prepared = match prepared {
            run::Preparation::Ready(prepared) => prepared,
            run::Preparation::ParseError(report) => {
                if self.json {
                    return Ok(crate::write_report(report, ExitCode::FAILURE));
                }
                print_report(report);
                return Ok(ExitCode::FAILURE);
            }
        };
        let leaderboard = prepared.leaderboard().is_some();
        let first = prepared.seed();
        let last = run::last_seed(first, count)?;
        let workers = run::worker_count(self.jobs.unwrap_or(usize::MAX), count);
        let entropy = self.entropy();
        let mut seeds = Vec::new();
        seeds.resize_with(count as usize, || None);
        let seeds = Mutex::new(seeds);
        let done = AtomicU32::new(0);
        let failed = AtomicU32::new(0);
        let stop = AtomicBool::new(false);
        let progress = std::io::stderr().is_terminal() && !self.json;
        run::run_seeds(
            prepared,
            first,
            count,
            workers,
            entropy,
            &stop,
            |ending| Seed::new(ending, leaderboard, self.json),
            |seed, row| {
                let row = row.unwrap_or_else(|error| Seed::lost(seed, &error, self.json));
                if !row.passed {
                    failed.fetch_add(1, Ordering::Relaxed);
                    if self.fail_fast {
                        stop.store(true, Ordering::Relaxed);
                    }
                }
                seeds.lock().unwrap()[(seed - first) as usize] = Some(row);
                let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
                if progress && (finished == count || finished.is_multiple_of(16)) {
                    eprint!(
                        "\r{finished}/{count} seeds, {} failed",
                        failed.load(Ordering::Relaxed)
                    );
                }
            },
        );
        if progress {
            eprint!("\r\x1b[2K");
        }
        let seeds = seeds.into_inner().unwrap().into_iter().flatten();
        let seeds = ManuallyDrop::new(seeds.collect::<Vec<_>>());
        let wall = began.elapsed().as_secs_f64();
        let passed = seeds.iter().filter(|seed| seed.passed).count();
        if let Some(path) = &self.csv {
            write_csv(path, &seeds)?;
        }
        let code = if passed == count as usize {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
        if self.json {
            let report = json!({
                "schema": "tfwr-sim-batch-v1",
                "mode": "normal",
                "rng_policies": false,
                "entropy": entropy.name(),
                "entry": prepared.entry(),
                "leaderboard": prepared.leaderboard(),
                "first_seed": first,
                "last_seed": last,
                "requested": count,
                "completed": seeds.len(),
                "passed": passed,
                "failed": seeds.len() - passed,
                "workers": workers,
                "wall_seconds": wall,
            });
            let mut provenance = json!({});
            prepared.attach_provenance(&mut provenance)?;
            let texts = seeds.iter().filter_map(|seed| seed.report.as_deref());
            return Ok(crate::write_output(code, |output| {
                write_batch(output, &report, texts, &provenance)
            }));
        }
        let scenario = prepared.leaderboard().unwrap_or("simulation");
        println!(
            "{scenario}: {} of {count} seeds ({first}..={last}) on {workers} worker(s) in {wall:.3} s ({:.0} runs/s)",
            seeds.len(),
            seeds.len() as f64 / wall.max(1e-9)
        );
        print_summary(&seeds, passed);
        Ok(code)
    }
}

/// What is kept of a seed of a batch: not its whole report, which would take
/// gigabytes for a million seeds.
struct Seed {
    seed: i32,
    passed: bool,
    /// None if no engine could run it.
    goal_met: Option<bool>,
    status: &'static str,
    simulated_ns: i64,
    operations: f64,
    final_drones: usize,
    /// Why it failed.
    reason: Option<Box<str>>,
    /// The text of the report, if that is asked for.
    report: Option<Box<str>>,
}
impl Seed {
    fn new(ending: &run::Ending, leaderboard: bool, json: bool) -> Self {
        let passed = ending.passed(leaderboard);
        let report = (json || !passed).then(|| ending.report());
        Self {
            seed: ending.seed,
            passed,
            goal_met: Some(ending.goal_met()),
            status: ending.status,
            simulated_ns: ending.simulated_ns(),
            operations: ending.operations,
            final_drones: ending.final_drones(),
            reason: report
                .as_ref()
                .filter(|_| !passed)
                .map(|report| failure_reason(report).into()),
            report: report
                .filter(|_| json)
                .map(|report| report.to_string().into()),
        }
    }
    /// One that no engine could run.
    fn lost(seed: i32, error: &str, json: bool) -> Self {
        let report = json!({"seed": seed, "status": "engine_error", "error": {"key": error}});
        Self {
            seed,
            passed: false,
            goal_met: None,
            status: "engine_error",
            simulated_ns: 0,
            operations: 0.0,
            final_drones: 0,
            reason: Some(failure_reason(&report).into()),
            report: json.then(|| report.to_string().into()),
        }
    }
    fn seconds(&self) -> f64 {
        self.simulated_ns as f64 / 1e9
    }
}

/// Writes `report` with the texts of all rows as its `runs`, then the fields
/// of `provenance`.
fn write_batch<'a>(
    output: &mut dyn Write,
    report: &Value,
    rows: impl Iterator<Item = &'a str>,
    provenance: &Value,
) -> std::io::Result<()> {
    let (report, provenance) = (report.to_string(), provenance.to_string());
    output.write_all(report.strip_suffix('}').expect("an object").as_bytes())?;
    output.write_all(b",\"runs\":[")?;
    for (index, row) in rows.enumerate() {
        if index > 0 {
            output.write_all(b",")?;
        }
        output.write_all(row.as_bytes())?;
    }
    output.write_all(b"]")?;
    let fields = provenance.strip_prefix('{').expect("an object");
    if fields != "}" {
        output.write_all(b",")?;
    }
    output.write_all(fields.as_bytes())
}

/// Linear-interpolated percentile of sorted values (`q` in 0..=1).
fn percentile(sorted: &[f64], q: f64) -> f64 {
    let rank = q * (sorted.len() - 1) as f64;
    let low = rank.floor() as usize;
    let high = rank.ceil() as usize;
    sorted[low] + (sorted[high] - sorted[low]) * (rank - low as f64)
}

fn print_summary(seeds: &[Seed], passed: usize) {
    println!("  passed {passed} of {}", seeds.len());
    if passed > 0 {
        let mut times: Vec<(f64, i32)> = seeds
            .iter()
            .filter(|seed| seed.passed)
            .map(|seed| (seed.seconds(), seed.seed))
            .collect();
        times.sort_by(|a, b| a.0.total_cmp(&b.0));
        let values: Vec<f64> = times.iter().map(|(time, _)| *time).collect();
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let deviation = (values.iter().map(|time| (time - mean).powi(2)).sum::<f64>()
            / values.len() as f64)
            .sqrt();
        let (best, best_seed) = times[0];
        let (worst, worst_seed) = times[times.len() - 1];
        println!(
            "  simulated time  mean {}  sd {deviation:.3} s",
            clock(mean)
        );
        println!(
            "                  p10 {}  median {}  p90 {}",
            clock(percentile(&values, 0.1)),
            clock(percentile(&values, 0.5)),
            clock(percentile(&values, 0.9)),
        );
        println!(
            "                  best {} (seed {best_seed})  worst {} (seed {worst_seed})",
            clock(best),
            clock(worst)
        );
    }
    let mut kinds: BTreeMap<&str, Vec<i32>> = BTreeMap::new();
    for seed in seeds {
        if let Some(reason) = &seed.reason {
            kinds.entry(reason).or_default().push(seed.seed);
        }
    }
    if kinds.is_empty() {
        return;
    }
    println!("  failures:");
    for (reason, seeds) in kinds {
        let shown: Vec<String> = seeds.iter().take(8).map(i32::to_string).collect();
        let more = if seeds.len() > 8 { ", ..." } else { "" };
        println!(
            "    {} x {reason} (seeds {}{more})",
            seeds.len(),
            shown.join(", ")
        );
    }
}

/// Formats seconds as m:ss.mmm (or s.mmm below a minute).
fn clock(seconds: f64) -> String {
    let millis = (seconds * 1000.0).round() as i64;
    let (minutes, millis) = (millis / 60_000, millis % 60_000);
    if minutes == 0 {
        format!("{}.{:03} s", millis / 1000, millis % 1000)
    } else {
        format!("{minutes}:{:02}.{:03}", millis / 1000, millis % 1000)
    }
}

pub(crate) fn failure_reason(row: &Value) -> String {
    let status = row["status"].as_str().unwrap_or("unknown");
    if let Some(key) = row["error"]["key"].as_str() {
        let location = &row["error"]["location"];
        return match (
            location["module"].as_str(),
            location["position"]["line"].as_u64(),
        ) {
            (Some(module), Some(line)) => format!("{key} at {module}.py:{line}"),
            _ => format!("{status}: {key}"),
        };
    }
    if status == "finished" {
        if row["goal_met"] != true {
            return "finished without reaching the goal".into();
        }
        return format!(
            "finished with {} drones still running",
            row["final_drones"].as_u64().unwrap_or_default()
        );
    }
    status.replace('_', " ")
}

fn write_csv(path: &Path, seeds: &[Seed]) -> Result<(), String> {
    let write = || {
        let mut file = BufWriter::new(fs::File::create(path)?);
        writeln!(
            file,
            "seed,passed,status,goal_met,simulated_seconds,simulated_ns,operations,final_drones,error"
        )?;
        for seed in seeds {
            let goal_met = seed
                .goal_met
                .map_or("null", |met| if met { "true" } else { "false" });
            let error = seed.reason.as_deref().unwrap_or_default();
            writeln!(
                file,
                "{},{},{},{goal_met},{:.9},{},{},{},\"{}\"",
                seed.seed,
                seed.passed,
                seed.status,
                seed.seconds(),
                seed.simulated_ns,
                seed.operations,
                seed.final_drones,
                error.replace('"', "\"\""),
            )?;
        }
        file.flush()
    };
    write().map_err(|error: std::io::Error| format!("{}: {error}", path.display()))
}

/// Scenario settings shared by the CLI and the UI.
pub(crate) struct RunSettings<'a> {
    pub leaderboard: Option<&'a str>,
    pub simulation: Option<&'a Value>,
    pub seed: i32,
    pub mining: bool,
    pub maximum: Option<i64>,
}

/// Builds an engine request from module sources (the entry included).
pub(crate) fn build_request(
    settings: &RunSettings,
    entry: &str,
    sources: Vec<(String, String)>,
) -> Result<Value, String> {
    let hashes = run::map_parallel(&sources, |(_, text)| digest(text.as_bytes()));
    let modules: Map<String, Value> = sources
        .iter()
        .zip(hashes)
        .map(|((name, _), hash)| (name.clone(), json!({"output_sha256": hash})))
        .collect();
    let mut request = json!({
        "schema": "tfwr-rust-run-v1",
        "mode": "normal",
        "rng_policies": false,
        "entry": entry,
        "seed": settings.seed,
        "installed_dlcs": u8::from(settings.mining),
        "compiler_manifest": {
            "mode": "normal",
            "entry": entry,
            "rng_references": [],
            "modules": modules,
        },
    });
    request["sources"] = Value::Object(
        sources
            .into_iter()
            .map(|(name, text)| (name, Value::String(text)))
            .collect(),
    );
    if let Some(leaderboard) = settings.leaderboard {
        request["leaderboard"] = Value::from(leaderboard);
    } else {
        request["items"] = Value::Object(Map::new());
        request["unlocks"] = Value::Array(vec![]);
        if let Some(settings) = settings.simulation {
            let fields = settings
                .as_object()
                .ok_or("simulation must be a JSON object")?;
            for (name, value) in fields {
                match name.as_str() {
                    "items" | "unlocks" | "globals" | "achievement_hats" => {
                        request[name] = value.clone()
                    }
                    _ => return Err(format!("unknown simulation field {name}")),
                }
            }
        }
    }
    if let Some(maximum) = settings.maximum {
        request["max_simulated_ns"] = Value::from(maximum);
    }
    Ok(request)
}

pub(crate) fn script_name(path: &Path) -> Result<&str, String> {
    let name = path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default();
    if name.is_empty()
        || path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_none_or(|extension| !extension.eq_ignore_ascii_case("py"))
    {
        return Err(format!(
            "expected a .py game script, got {}",
            path.display()
        ));
    }
    Ok(name)
}

pub(crate) fn module_name(path: &Path) -> Result<&str, String> {
    let name = script_name(path)?;
    let valid = matches!(name.as_bytes(), [first, rest @ ..]
        if (first.is_ascii_alphabetic() || *first == b'_')
            && rest.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_'));
    if !valid {
        return Err(format!(
            "expected a game script named like my_script.py, got {}",
            path.display()
        ));
    }
    Ok(name)
}

pub(crate) fn read_sources(
    entry: &Path,
    extras: &[PathBuf],
    siblings: bool,
) -> Result<Vec<(String, String)>, String> {
    let file = entry.file_name().ok_or("expected a script file")?;
    let parent = entry
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent
        .canonicalize()
        .map_err(|error| format!("{}: {error}", parent.display()))?;
    let entry = parent.join(file);
    let mut paths = Vec::new();
    if siblings {
        for item in
            fs::read_dir(&parent).map_err(|error| format!("{}: {error}", parent.display()))?
        {
            let item = item.map_err(|error| error.to_string())?;
            let path = item.path();
            if path != entry && module_name(&path).is_ok() {
                // The listing's own file type, unless a link must be followed.
                let file = match item.file_type() {
                    Ok(kind) if !kind.is_symlink() => kind.is_file(),
                    _ => path.is_file(),
                };
                if file {
                    paths.push((path, false));
                }
            }
        }
        paths.sort();
    }
    paths.extend(extras.iter().map(|path| (path.clone(), true)));
    paths.push((entry.clone(), true));
    // Choose the modules in order, stopping at the first error; then read
    // them together. A read error comes before any later error, as it would
    // when each module is read in turn.
    let mut chosen: Vec<(String, PathBuf)> = Vec::new();
    let mut failure = None;
    // Each module's path, and its canonical form once known. A sibling of
    // the (canonical) entry directory is canonicalized only on a name clash.
    let mut registered: BTreeMap<String, (PathBuf, Option<PathBuf>)> = BTreeMap::new();
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|error| format!("{}: {error}", path.display()))
    };
    for (path, explicit) in paths {
        let step = (|| {
            let name = if path == entry {
                script_name(&path)?
            } else {
                module_name(&path)?
            }
            .to_owned();
            let resolved = if explicit {
                Some(canonical(&path)?)
            } else {
                None
            };
            if let Some((prior_path, prior)) = registered.get_mut(&name) {
                let prior = match prior {
                    Some(prior) => prior.clone(),
                    None => prior.insert(canonical(prior_path)?).clone(),
                };
                let resolved = match resolved {
                    Some(resolved) => resolved,
                    None => canonical(&path)?,
                };
                if prior == resolved {
                    return Ok(None);
                }
                return Err(format!(
                    "duplicate module {name}. Use --no-siblings to choose modules explicitly."
                ));
            }
            registered.insert(name.clone(), (path.clone(), resolved));
            Ok(Some(name))
        })();
        match step {
            Ok(Some(name)) => chosen.push((name, path)),
            Ok(None) => {}
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    let texts = run::map_parallel(&chosen, |(_, path)| {
        fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
    });
    let mut sources = Vec::with_capacity(chosen.len());
    for ((name, _), text) in chosen.into_iter().zip(texts) {
        sources.push((name, text?));
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(sources),
    }
}

fn read_json(path: &Path) -> Result<Value, String> {
    let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    serde_json::from_slice(bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn extract_command(args: &[String]) -> Result<ExitCode, String> {
    let options = AssetOptions::parse(args)?;
    let directory = Bundle::refresh_at(options.directory.as_deref(), options.game_root.as_deref())?;
    println!("Extracted local game data to {}", directory.display());
    Ok(ExitCode::SUCCESS)
}

fn list_command(args: &[String]) -> Result<ExitCode, String> {
    let (option, flags) = args
        .split_first()
        .ok_or("list expects leaderboards, items, or unlocks")?;
    let bundle = AssetOptions::parse(flags)?.open()?;
    for name in catalogue_names(&bundle, option)? {
        println!("{name}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Sorted names of enabled leaderboards, items or unlocks in a bundle.
pub(crate) fn catalogue_names(bundle: &Bundle, option: &str) -> Result<Vec<String>, String> {
    Ok(catalogue_records(bundle, option)?.into_keys().collect())
}

/// The enabled leaderboard, item or unlock records of a bundle, by name.
pub(crate) fn catalogue_records(
    bundle: &Bundle,
    option: &str,
) -> Result<BTreeMap<String, Value>, String> {
    let (kind, key) = match option {
        "leaderboards" => ("LeaderboardSO", "leaderboardName"),
        "items" => ("ItemSO", "itemName"),
        "unlocks" => ("UnlockSO", "unlockName"),
        _ => return Err("list expects leaderboards, items, or unlocks".into()),
    };
    let data = read_json(&bundle.data)?;
    let rows = data["objects"]
        .as_array()
        .ok_or("invalid asset catalogue")?;
    Ok(rows
        .iter()
        .filter(|row| row["type"] == kind)
        .map(|row| &row["fields"])
        .filter(|fields| fields["enabled"] != false && fields["enabled"] != 0)
        .filter_map(|fields| {
            let name = fields[key].as_str().filter(|name| !name.is_empty())?;
            Some((name.to_owned(), fields.clone()))
        })
        .collect())
}

fn print_report(report: &Value) {
    if let Some(output) = report["output"].as_array() {
        for line in output.iter().filter_map(Value::as_str) {
            println!("{line}");
        }
    }
    if let Some(error) = report["error"]["key"].as_str() {
        let location = &report["error"]["location"];
        let module = location["module"]
            .as_str()
            .or_else(|| report["error"]["module"].as_str());
        let line = location["position"]["line"]
            .as_u64()
            .or_else(|| location["line"].as_u64());
        if let (Some(module), Some(line)) = (module, line) {
            eprintln!("{error} ({module}.py, line {line})");
        } else {
            eprintln!("{error}");
        }
        return;
    }
    let time = report["simulated_ns"].as_i64().unwrap_or_default();
    let seconds = time / 1_000_000_000;
    let nanos = time % 1_000_000_000;
    if report["status"] == "finished" {
        eprintln!("Finished at {seconds}.{nanos:09} s simulated");
        if report["leaderboard"].is_string() && report["goal_met"] == false {
            eprintln!("Leaderboard goal was not reached");
        }
    } else {
        let status = report["status"]
            .as_str()
            .unwrap_or("unknown")
            .replace('_', " ");
        eprintln!("Stopped at {seconds}.{nanos:09} s simulated ({status})");
    }
}

#[cfg(test)]
mod tests {
    use super::Options;

    #[test]
    fn validates_batch_arguments() {
        let args = |values: &[&str]| values.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(Options::parse(&args(&["entry.py"])).is_ok());
        assert!(Options::parse(&args(&["entry.py", "--jobs", "2"])).is_err());
        assert!(
            Options::parse(&args(&[
                "entry.py",
                "--leaderboard",
                "hay",
                "--count",
                "2",
                "--jobs",
                "2"
            ]))
            .is_ok()
        );
    }
}
