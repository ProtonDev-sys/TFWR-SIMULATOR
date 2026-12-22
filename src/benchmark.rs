//! Matched-fixture development benchmark. This is not the public run API.
//! Initial/terminal observers are retained for exact result comparison; their
//! cost is explicitly included in the reported phases, as in the native probe.
use crate::{
    board::{Goal, RunConfig},
    numeric::Duration,
    runtime::Progress,
    vm::fast::{Abort, Engine, Freedom},
};
use serde_json::{Value as Json, json};
use std::{path::Path, time::Instant};

pub fn execute(assets: &Path, binding: &Path, fixture_path: &Path) -> Result<Json, String> {
    let overall = Instant::now();
    let fixture: Json =
        serde_json::from_slice(&std::fs::read(fixture_path).map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
    if fixture.get("mode").is_some_and(|mode| mode != "normal")
        || fixture
            .get("rng_policies")
            .is_some_and(|policies| policies != false)
        || fixture["goal_trace"] != true
    {
        return Err(
            "benchmark requires a normal controlled fixture with completion metadata".into(),
        );
    }
    let maximum = fixture["max_steps"]
        .as_u64()
        .filter(|steps| *steps > 0 && *steps <= i32::MAX as u64)
        .ok_or("invalid benchmark step bound")?;
    if fixture["trace_interval"]
        .as_u64()
        .is_none_or(|interval| interval <= maximum)
    {
        return Err("benchmark requires terminal-only checkpoints (interval > max_steps)".into());
    }
    fixture["entropy_fixture_seed"]
        .as_i64()
        .and_then(|seed| i32::try_from(seed).ok())
        .ok_or("benchmark requires explicit int32 entropy fixture input")?;
    let goal = Duration(fixture["goal"].as_i64().unwrap_or(1_000_000_000_000));
    let unbounded = goal.0 >= 100_000_000_000_000;
    let run_goal = if unbounded { Duration(i64::MAX) } else { goal };
    let mut banned = crate::fxhash::FxHashSet::default();
    let mut retries = 0usize;
    // The run's own engine choice: the fast engine unless it cannot run the
    // fixture, then the reference.
    let mut freedom = Freedom::FULL;
    let mut fast = fixture["allow_locked_features"] != true && fixture.get("globals").is_none();
    let entry = fixture["entry"].as_str().unwrap_or("entry");
    let (execution, host, initial, performed, initialization, elapsed) = loop {
        let overall = Instant::now();
        let (mut execution, mut host) =
            crate::verify_runtime::construct(assets, binding, &fixture)?;
        if unbounded {
            execution.world.set_unbounded_goal(true);
        }
        if retries < 32 {
            execution
                .vm
                .heap
                .enable_sharing(crate::value::Sharing::new(banned.clone()));
        }
        let initial = crate::verify_runtime::detailed_snapshot(&execution, &host, &fixture)?;
        let initialization = overall.elapsed().as_secs_f64();
        let began = Instant::now();
        let mut performed = 0_u64;
        if fast {
            let run = Engine::take_over(execution, host, entry, freedom).and_then(|mut engine| {
                let end = engine.run(run_goal)?;
                Ok((engine, end))
            });
            let (engine, (progress, events)) = match run {
                Ok(run) => run,
                Err(Abort::Overtaken(allowed)) if allowed != freedom => {
                    freedom = allowed;
                    continue;
                }
                Err(_) => {
                    fast = false;
                    continue;
                }
            };
            performed = events;
            (execution, host) = engine.into_execution();
            if progress == Progress::Goal || events > maximum {
                return Err("benchmark exceeded its fixture's bounds".into());
            }
        }
        while !fast
            && !execution.stopped
            && !execution.world.clock.paused
            && execution.world.clock.now < run_goal
        {
            if performed == maximum {
                return Err("benchmark exceeded fixture scheduler step bound".into());
            }
            let progress = execution.advance(run_goal, &mut host)?;
            performed += 1;
            if execution.vm.heap.sharing_violated() {
                break;
            }
            if matches!(progress, Progress::Deadlocked | Progress::Fault) {
                return Err(format!("benchmark failed: {progress:?}"));
            }
            if !matches!(progress, Progress::Timer | Progress::Execution) {
                break;
            }
        }
        if let Some(sharing) = execution.vm.heap.take_sharing()
            && let Some(site) = sharing.violation
        {
            banned.insert(site);
            retries += 1;
            continue;
        }
        let elapsed = began.elapsed().as_secs_f64();
        break (execution, host, initial, performed, initialization, elapsed);
    };
    let _ = overall;
    let mut steps = vec![];
    let mut indices = vec![];
    if performed != 0 {
        steps.push(crate::verify_runtime::detailed_snapshot(
            &execution, &host, &fixture,
        )?);
        indices.push(performed);
    }
    let board_goal = if let Some(board) = fixture["leaderboard"].as_str() {
        RunConfig::leaderboard(
            &host.catalogue,
            board,
            fixture["installed_dlcs"].as_u64().unwrap_or(0) as u32,
            &[],
        )
        .map_err(|error| error.to_string())?
        .goal
    } else {
        Goal::Simulation
    };
    let completion = json!({"executing":!execution.stopped,"paused":execution.world.clock.paused,
        "goal_met":execution.stopped && board_goal.met(&execution.world),
        "live_states":execution.states().iter().flatten().count(),"time":execution.world.clock.now.0});
    if completion["executing"] != false
        || completion["paused"] != false
        || completion["goal_met"] != true
    {
        return Err("benchmark fixture did not finish and meet its actual goal".into());
    }
    Ok(crate::verify_world::snapshot_object([
        ("initial", initial),
        ("steps", Json::Array(steps)),
        ("step_indices", json!(indices)),
        ("completion", completion),
        (
            "measurements",
            json!({"initialization_wall_seconds":initialization,
            "execution_wall_seconds":elapsed,"includes_checkpoint_overhead":true}),
        ),
    ]))
}
