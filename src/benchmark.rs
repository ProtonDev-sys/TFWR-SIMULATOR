//! Matched-fixture development benchmark. This is not the public run API.
//! Initial/terminal observers are retained for exact result comparison; their
//! cost is explicitly included in the reported phases, as in the native probe.
use crate::{
    board::{Goal, RunConfig},
    numeric::Duration,
    runtime::Progress,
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
    let (mut execution, mut host) = crate::verify_runtime::construct(assets, binding, &fixture)?;
    let initial = crate::verify_runtime::detailed_snapshot(&execution, &host, &fixture)?;
    let initialization = overall.elapsed().as_secs_f64();
    let began = Instant::now();
    let mut performed = 0_u64;
    while !execution.stopped && !execution.world.clock.paused && execution.world.clock.now < goal {
        if performed == maximum {
            return Err("benchmark exceeded fixture scheduler step bound".into());
        }
        let progress = execution.advance(goal, &mut host)?;
        performed += 1;
        if matches!(progress, Progress::Deadlocked | Progress::Fault) {
            return Err(format!("benchmark failed: {progress:?}"));
        }
        if !matches!(progress, Progress::Timer | Progress::Execution) {
            break;
        }
    }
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
    let elapsed = began.elapsed().as_secs_f64();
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
