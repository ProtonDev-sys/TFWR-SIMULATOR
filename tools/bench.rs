//! Stress benchmarks with exact-result checks. From the repository root, after
//! `cargo build --release`:
//!
//!   cargo run --release --example bench                     time the stress suite, check results
//!   cargo run --release --example bench -- --record         record the expected results
//!   cargo run --release --example bench -- --baseline OLD   also time OLD and compare its results
//!   cargo run --release --example bench -- --route path/to/script.py:leaderboard[:mining][:seeds]
//!
//! The suite is bench/stress/manifest.txt. Each run uses --repeatable worlds, so
//! results are exact and comparable: everything but wall-clock times and the
//! engine hash must match the recorded file (or the baseline's result). Times are
//! the best of --reps runs (default 3) on --jobs workers (default 1). Extra
//! --route entries, such as private leaderboard scripts, are only compared with
//! the baseline, so they need --baseline. Pass --game-root or --assets-dir as
//! for tfwr-sim when the game is not found on its own.
use serde_json::Value;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Case {
    script: PathBuf,
    board: String,
    mining: bool,
    seeds: u32,
    /// The recorded result, for suite cases.
    expected: Option<PathBuf>,
}

impl Case {
    fn label(&self) -> String {
        let name = self
            .script
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy();
        format!("{name} @ {}", self.board)
    }
    fn run(&self, exe: &Path, jobs: u32, extra: &[String]) -> Result<(Value, f64)> {
        let mut command = Command::new(exe);
        command
            .arg(&self.script)
            .args(["--leaderboard", &self.board, "--no-siblings", "--seed", "1"])
            .args(["--count", &self.seeds.to_string()])
            .args(["--jobs", &jobs.to_string(), "--repeatable", "--json"])
            .args(extra);
        if self.mining {
            command.arg("--mining-dlc");
        }
        let output = command.output()?;
        // Stress scripts do not meet leaderboard goals, so tfwr-sim reports
        // failed seeds; only a missing report is an error.
        let mut result: Value = serde_json::from_slice(&output.stdout).map_err(|_| {
            format!(
                "{} failed: {}",
                self.label(),
                String::from_utf8_lossy(&output.stderr)
            )
        })?;
        let wall = result["wall_seconds"].as_f64().ok_or("no wall_seconds")?;
        strip(&mut result);
        Ok((result, wall))
    }
}

/// Removes what changes between identical runs: wall-clock times, the worker
/// count and the engine's own hash.
fn strip(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in ["wall_seconds", "timing", "workers", "engine_sha256"] {
                map.remove(key);
            }
            map.values_mut().for_each(strip);
        }
        Value::Array(values) => values.iter_mut().for_each(strip),
        _ => {}
    }
}

fn suite(root: &Path) -> Result<Vec<Case>> {
    let manifest = fs::read_to_string(root.join("bench/stress/manifest.txt"))?;
    let mut cases = vec![];
    for line in manifest.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let words: Vec<_> = line.split_whitespace().collect();
        let [script, board, seeds, rest @ ..] = words.as_slice() else {
            return Err(format!("bad manifest line: {line}").into());
        };
        cases.push(Case {
            script: root.join("bench/stress").join(format!("{script}.py")),
            board: board.to_string(),
            mining: rest == ["mining"],
            seeds: seeds.parse()?,
            expected: Some(
                root.join("bench/expected")
                    .join(format!("{script}.{board}.json")),
            ),
        });
    }
    Ok(cases)
}

fn route(spec: &str) -> Result<Case> {
    let (file, rest) = spec
        .rsplit_once(".py:")
        .ok_or("expected --route SCRIPT.py:LEADERBOARD[:mining][:SEEDS]")?;
    let mut parts = rest.split(':');
    let board = parts.next().unwrap_or_default().to_string();
    let (mut mining, mut seeds) = (false, 4);
    for part in parts {
        match part {
            "mining" => mining = true,
            number => seeds = number.parse()?,
        }
    }
    Ok(Case {
        script: format!("{file}.py").into(),
        board,
        mining,
        seeds,
        expected: None,
    })
}

fn best(case: &Case, exe: &Path, jobs: u32, reps: u32, extra: &[String]) -> Result<(Value, f64)> {
    let (result, mut wall) = case.run(exe, jobs, extra)?;
    for _ in 1..reps {
        let (again, time) = case.run(exe, jobs, extra)?;
        if again != result {
            return Err(format!("{} is not repeatable", case.label()).into());
        }
        wall = wall.min(time);
    }
    Ok((result, wall))
}

fn main() -> Result<()> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Examples are built into a directory next to the program.
    let mut exe = env::current_exe()?;
    exe.pop();
    exe.set_file_name(format!("tfwr-sim{}", env::consts::EXE_SUFFIX));
    let (mut baseline, mut record, mut reps, mut jobs) = (None, false, 3, 1);
    let (mut routes, mut extra, mut only_routes) = (vec![], vec![], false);
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--exe" => exe = value()?.into(),
            "--baseline" => baseline = Some(PathBuf::from(value()?)),
            "--record" => record = true,
            "--reps" => reps = value()?.parse()?,
            "--jobs" => jobs = value()?.parse()?,
            "--route" => routes.push(route(&value()?)?),
            "--routes-only" => only_routes = true,
            "--game-root" | "--assets-dir" => {
                let path = value()?;
                extra.extend([arg.clone(), path]);
            }
            _ => return Err(format!("unknown argument {arg}").into()),
        }
    }
    if !routes.is_empty() && baseline.is_none() {
        return Err("--route results are compared with --baseline, so pass one".into());
    }
    if !exe.is_file() {
        return Err(format!("{} is missing. Run cargo build --release.", exe.display()).into());
    }
    let mut cases = if only_routes { vec![] } else { suite(&root)? };
    cases.extend(routes);
    println!(
        "{:<34} {:>9} {:>9} {:>8}  result",
        "case", "new (s)", "base (s)", "speedup"
    );
    let (mut total, mut total_base, mut failures) = (0.0, 0.0, 0);
    for case in &cases {
        let (result, wall) = best(case, &exe, jobs, reps, &extra)?;
        total += wall;
        let mut verdict = String::new();
        if let Some(expected) = &case.expected {
            if record {
                fs::create_dir_all(expected.parent().unwrap())?;
                fs::write(expected, serde_json::to_string_pretty(&result)? + "\n")?;
                verdict = "recorded".into();
            } else {
                let recorded: Value = serde_json::from_slice(&fs::read(expected)?)?;
                verdict = if recorded == result {
                    "exact"
                } else {
                    "DIFFERS"
                }
                .into();
            }
        }
        let (base, speedup) = match &baseline {
            Some(path) => {
                let (base_result, base_wall) = best(case, path, jobs, reps, &extra)?;
                total_base += base_wall;
                if base_result != result {
                    verdict = "DIFFERS from baseline".into();
                } else if verdict.is_empty() {
                    verdict = "same as baseline".into();
                }
                (
                    format!("{base_wall:9.3}"),
                    format!("{:7.2}x", base_wall / wall),
                )
            }
            None => (String::new(), String::new()),
        };
        failures += usize::from(verdict.starts_with("DIFFERS"));
        println!(
            "{:<34} {wall:9.3} {base:>9} {speedup:>8}  {verdict}",
            case.label()
        );
    }
    let (base, speedup) = if baseline.is_some() {
        (
            format!("{total_base:9.3}"),
            format!("{:7.2}x", total_base / total),
        )
    } else {
        (String::new(), String::new())
    };
    println!("{:<34} {total:9.3} {base:>9} {speedup:>8}", "total");
    if failures > 0 {
        return Err(format!("{failures} case(s) differ").into());
    }
    Ok(())
}
