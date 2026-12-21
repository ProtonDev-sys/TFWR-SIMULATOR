use super::*;
use crate::{runtime::simulation::Call, value::Value};

// Achievements.GetUnlockedHatNames queries these names against the parked farm.
const ACHIEVEMENT_HATS: &[&str] = &[
    "golden_carrot_hat",
    "golden_cactus_hat",
    "golden_gold_hat",
    "golden_tree_hat",
    "golden_pumpkin_hat",
    "golden_sunflower_hat",
    "carrot_hat",
    "cactus_hat",
    "gold_hat",
    "tree_hat",
    "pumpkin_hat",
    "sunflower_hat",
    "bucket",
    "coal_hat",
    "rice_hat",
    "quartz_hat",
    "bamboo_hat",
    "dynamite_hat",
    "mushroom_hat",
    "traffic_cone",
    "traffic_cone_stack",
    "wizard_hat",
];

impl LiveGame {
    pub(super) fn start_child(&mut self, call: Call) -> Result<(), String> {
        // Native StartLeaderboard simply unpauses the parent with None when a
        // requested window is missing or its cached program cannot be parsed.
        let Some(source) = self.sources.get(&call.entry) else {
            self.execution.as_mut().unwrap().world.clock.paused = false;
            return Ok(());
        };
        let environment = self.catalogue.parser_environment();
        let parsed = parse::parse(&source.encode_utf16().collect::<Vec<_>>(), &environment)
            .and_then(|program| {
                parse::validate(&program)?;
                Ok(program)
            });
        let Ok(program) = parsed else {
            self.execution.as_mut().unwrap().world.clock.paused = false;
            return Ok(());
        };
        let world = self.world();
        let hats = ACHIEVEMENT_HATS
            .iter()
            .filter(|name| world.unlocks.is_unlocked(name, &self.catalogue))
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        let opened = || {
            json!({"kind":"child_started","entry":call.entry,"unlocks":call.unlocks,"items":
            self.catalogue.items.iter().map(|def|(&def.name,call.items.items[def.id].to_bits().to_string())).collect::<BTreeMap<_,_>>(),
            "globals":call.globals,"seed":call.seed,"scale":call.scale})
        };
        let opened = if self.host.controller_events.attached() {
            Some(opened())
        } else {
            None
        };
        let run = RunConfig::simulation(
            &self.catalogue,
            call.unlocks,
            call.items,
            world.unlocks.installed_dlcs(),
            call.seed,
            &hats,
        )
        .map_err(|e| e.to_string())?;
        let mut child = Self::construct(self.catalogue.clone(), run, None)?;
        child.simulation_globals = Some(call.globals);
        child.set_sources(self.sources.clone());
        child.start_parsed(&call.entry, Arc::new(program), environment)?;
        self.child = Some((Box::new(child), call.scale));
        if let Some(event) = opened {
            self.host.controller_events.emit(|| event, true);
        }
        Ok(())
    }

    pub(super) fn advance_child(&mut self, real: Duration, scale: f64, budget: Duration) -> Status {
        let (child, requested) = self.child.as_mut().unwrap();
        let child_scale = if scale == f64::INFINITY {
            scale
        } else {
            *requested
        };
        let status = child.advance(real, child_scale, budget);
        self.host.output.append(&mut child.host.output);
        match status {
            Status::Finished => {
                let final_time = child.world().clock.now;
                let elapsed = final_time.seconds();
                self.host.controller_events.emit(
                    || json!({"kind":"child_finished","time_ns":final_time.0}),
                    true,
                );
                self.child = None;
                let parent = self.execution.as_mut().unwrap();
                let main = parent.world.main_drone;
                parent.thread_mut(main).unwrap().active.value = Value::Number(elapsed);
                parent.world.clock.paused = false;
            }
            Status::Error => {
                self.error = child.error.clone();
                self.status = Status::Error;
            }
            _ => {}
        }
        self.status()
    }
}
