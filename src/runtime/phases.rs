//! Lock-separated scheduler rounds. No host pointer or borrowed value survives
//! either call. The caller refreshes its port under the matching native lock.
use super::{Execution, port::SchedulerWorld};
use crate::{numeric::Duration, vm::Host};

#[derive(Clone, Copy, Debug)]
pub struct PhaseFrame {
    /// Monotonically increasing native Execute invocation ID (not round ID).
    pub execute_epoch: u64,
    /// True exactly once per Execute; continuation rounds retain its op target.
    pub first: bool,
    /// Absolute simulation horizon, excluding any earlier native timer.
    pub target_time: Duration,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Commit,
    Continue,
    Yield,
    Pause,
    Finish,
    Fault,
}
#[derive(Clone, Copy, Debug)]
pub struct PhasePlan {
    pub id: u64,
    pub decision: Decision,
    pub target_ops: f64,
}
#[derive(Clone, Copy, Debug)]
pub struct PhaseCommit {
    pub decision: Decision,
    pub global_ops: f64,
    pub next_time: Duration,
}
#[derive(Clone, Copy)]
pub(super) struct Round {
    pub target: f64,
    pub previous: f64,
    pub minimum: f64,
    pub advance_ops: f64,
    pub dependencies: bool,
}
#[derive(Default)]
pub(super) struct PhaseState {
    pub pending: Option<(u64, Round)>,
    pub dependencies: bool,
    epoch: Option<u64>,
    target: f64,
    serial: u64,
    continuing: bool,
}

impl<W: SchedulerWorld> Execution<W> {
    fn phase_fault(&mut self, key: &str) {
        let drone = self.world.main_drone();
        self.native_fault = Some(super::Failure {
            key: key.into(),
            drone,
            location: self
                .states
                .get(drone)
                .and_then(Option::as_ref)
                .and_then(|s| s.active.current),
            start: -1,
            end: -1,
        });
    }
    fn phase_decision(&self) -> Option<Decision> {
        if self.native_fault.is_some() {
            Some(Decision::Fault)
        } else if self.stopped {
            Some(Decision::Finish)
        } else if self.failure.is_some() || self.world.paused() {
            Some(Decision::Pause)
        } else {
            None
        }
    }
    /// Run under lockExecution only; does not change world clock, Power or
    /// apply effects. Inspect between calls, never through callback reentry.
    pub fn vm_phase(
        &mut self,
        frame: PhaseFrame,
        host: &mut impl Host,
    ) -> Result<PhasePlan, String> {
        if self.phase.pending.is_some() {
            return Err("pending_scheduler_phase".into());
        }
        if frame.first {
            if self
                .phase
                .epoch
                .is_some_and(|epoch| frame.execute_epoch <= epoch)
            {
                return Err("stale_execute_epoch".into());
            }
        } else if self.phase.epoch != Some(frame.execute_epoch) || !self.phase.continuing {
            return Err("invalid_execute_continuation".into());
        }
        if let Some(decision) = self.phase_decision() {
            return Ok(PhasePlan {
                id: 0,
                decision,
                target_ops: self.global_ops,
            });
        }
        if frame.first {
            self.phase.epoch = Some(frame.execute_epoch);
            self.phase.target = (self.global_ops
                + 199.0_f64
                    .min((frame.target_time - self.world.now()).ratio(self.world.op_duration())))
            .floor();
        }
        self.vm.allow_locked_features = self.allow_locked_features;
        self.schedule.refresh_all(&self.states);
        let round = self.vm_round(self.phase.target, host);
        self.phase.serial = self
            .phase
            .serial
            .checked_add(1)
            .ok_or("scheduler_plan_overflow")?;
        let id = self.phase.serial;
        // Native Execution publishes the post-speculation minimum under
        // lockExecution, except when a debugger stopping point ends the VM
        // pass early. That path preserves the previous global counter.
        // Clock/Power/effects still belong to commit.
        if !self.vm.observe_nodes
            || !self
                .states
                .iter()
                .flatten()
                .any(|state| state.observer_paused)
        {
            self.global_ops = round.minimum;
        }
        self.phase.dependencies |= round.dependencies;
        self.phase.pending = Some((id, round));
        if let Err(error) =
            self.world
                .sync_states(&self.vm, &self.states, self.global_ops, self.next_time)
        {
            self.phase.pending = None;
            self.phase_fault(&error);
            return Err(error);
        }
        Ok(PhasePlan {
            id,
            decision: Decision::Commit,
            target_ops: round.target,
        })
    }
    /// Run under lockSimulation only, after releasing lockExecution. Refresh
    /// pause/stop/time/speed inputs in the port first. A plan is single-use even
    /// when a callback faults; callers must poison, never retry a failed commit.
    pub fn commit_phase(
        &mut self,
        id: u64,
        frame: PhaseFrame,
        host: &mut impl Host,
    ) -> Result<PhaseCommit, String> {
        if self.phase.epoch != Some(frame.execute_epoch)
            || self
                .phase
                .pending
                .as_ref()
                .is_none_or(|(pending, _)| *pending != id)
        {
            return Err("stale_scheduler_plan".into());
        }
        let (_, round) = self.phase.pending.take().unwrap();
        self.phase.continuing = false;
        let decision = if let Some(decision) = self.phase_decision() {
            decision
        } else {
            self.schedule.refresh_all(&self.states);
            let continuing = match self.commit_round(round, host) {
                Ok(value) => value,
                Err(error) => {
                    self.phase_fault(&error);
                    return Err(error);
                }
            };
            let decision = self.phase_decision().unwrap_or(if continuing {
                Decision::Continue
            } else {
                Decision::Yield
            });
            self.phase.continuing = decision == Decision::Continue;
            decision
        };
        if let Err(error) =
            self.world
                .sync_states(&self.vm, &self.states, self.global_ops, self.next_time)
        {
            self.phase.pending = None;
            self.phase_fault(&error);
            return Err(error);
        }
        Ok(PhaseCommit {
            decision,
            global_ops: self.global_ops,
            next_time: self.next_time,
        })
    }
    /// Cancellation between phase calls. Native cleanup remains a lifecycle
    /// callback; outstanding plans become invalid before any further effects.
    pub fn stop(&mut self) -> Result<(), String> {
        self.phase.pending = None;
        self.phase.continuing = false;
        if !self.stopped {
            self.stopped = true;
            self.world.finish_execution()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::Services,
        random::MonoRandom,
        runtime::port::{
            EffectError, EffectPolicy, EffectReply, SchedulerEvent, SpawnRequest, SpawnedDrone,
        },
        surface::{Advance, World},
        vm::{Request, Thread, Vm},
    };
    use serde_json::{Value as Json, json};
    use std::path::PathBuf;

    // Host adapter with no SimulationDriver: the test's native-style outer
    // timer loop owns advancement, while the shared scheduler owns all VM work.
    struct MockHostWorld {
        inner: World,
        effects: Vec<u16>,
        events: Vec<&'static str>,
        fail_effect: bool,
        paid_failure: bool,
        counters: Option<crate::runtime::port::StateCounters>,
    }
    impl SchedulerWorld for MockHostWorld {
        fn now(&self) -> Duration {
            self.inner.now()
        }
        fn op_duration(&self) -> Duration {
            self.inner.op_duration()
        }
        fn action_ops(&self) -> f64 {
            self.inner.action_ops()
        }
        fn operation_ops(&self) -> f64 {
            self.inner.operation_ops()
        }
        fn paused(&self) -> bool {
            self.inner.paused()
        }
        fn main_drone(&self) -> usize {
            self.inner.main_drone()
        }
        fn unlock_generation(&self) -> u64 {
            self.inner.unlock_generation()
        }
        fn max_drones(&self) -> usize {
            self.inner.max_drones()
        }
        fn allow_dig(&self) -> bool {
            self.inner.allow_dig()
        }
        fn allow_jump(&self) -> bool {
            self.inner.allow_jump()
        }
        fn add_operations(&mut self, n: f64) -> Result<(), String> {
            SchedulerWorld::add_operations(&mut self.inner, n)
        }
        fn consume_power_operations(&mut self, n: f64) -> Result<(), String> {
            SchedulerWorld::consume_power_operations(&mut self.inner, n)
        }
        fn pause(&mut self, drone: usize) -> Result<(), String> {
            self.inner.pause(drone)
        }
        fn assert_feature_unlocked(&self, name: &'static str) -> Result<(), String> {
            SchedulerWorld::assert_feature_unlocked(&self.inner, name)
        }
        fn spawn_drone(
            &mut self,
            request: SpawnRequest<'_>,
            vm: &mut Vm,
        ) -> Result<SpawnedDrone, String> {
            self.inner.spawn_drone(request, vm)
        }
        fn remove_drone(&mut self, drone: usize) -> Result<(), String> {
            SchedulerWorld::remove_drone(&mut self.inner, drone)
        }
        fn finish_execution(&mut self) -> Result<(), String> {
            self.events.push("finish");
            SchedulerWorld::finish_execution(&mut self.inner)
        }
        fn script_random(&mut self, drone: usize) -> Result<Option<MonoRandom>, String> {
            self.inner.script_random(drone)
        }
        fn digging_remaining(&self, drone: usize) -> Option<Duration> {
            self.inner.digging_remaining(drone)
        }
        fn sync_states(
            &mut self,
            _: &Vm,
            _: &[Option<Box<Thread>>],
            _: f64,
            _: Duration,
        ) -> Result<(), String> {
            self.events.push("sync");
            Ok(())
        }
        fn event(&mut self, event: SchedulerEvent<'_>, _: &Vm) -> Result<(), String> {
            self.events.push(match event {
                SchedulerEvent::Error(_) => "error",
                SchedulerEvent::Wait { .. } => "wait",
                SchedulerEvent::Retired { .. } => "retire",
                SchedulerEvent::Cleared { .. } => "clear",
            });
            Ok(())
        }
        fn take_counters(&mut self, _: usize) -> Option<crate::runtime::port::StateCounters> {
            self.counters.take()
        }
        fn apply_effect(
            &mut self,
            drone: usize,
            request: &Request,
            vm: &mut Vm,
            host: &mut impl Host,
            policy: EffectPolicy,
        ) -> Result<EffectReply, EffectError> {
            self.effects.push(request.code);
            if self.paid_failure {
                self.counters = Some(crate::runtime::port::StateCounters {
                    op_count: 123.25,
                    last_consumed: 122.75,
                });
                return Err(EffectError::AppliedScript {
                    key: "native_script_error".into(),
                    start: 42,
                    end: 49,
                    reply: Box::new(EffectReply {
                        value: crate::value::Value::None,
                        operations: 200.0,
                        consumed_operations: 0.0,
                        clear_spawned: false,
                        rebases: vec![],
                    }),
                });
            }
            if self.fail_effect {
                return Err(EffectError::HostFault("injected_host_fault".into()));
            }
            self.inner.apply_effect(drone, request, vm, host, policy)
        }
    }
    fn construct(source: &str) -> (Execution, Services) {
        let root = std::env::var_os("TFWR_LIVE_ASSETS")
            .map(PathBuf::from)
            .expect("TFWR_LIVE_ASSETS must point to data.json and binding.json");
        let (mut run, host) = crate::verify_runtime::construct(&root.join("data.json"), &root.join("binding.json"),
            &json!({"seed": 7, "source": source, "items": {}, "unlocks": ["expand","speed","megafarm"], "world_size":[4,4]})).unwrap();
        run.allow_locked_features = true;
        for name in crate::ast::BUILTINS {
            run.world.unlock(name, 1).unwrap();
        }
        (run, host)
    }
    fn mock(source: &str) -> (Execution<MockHostWorld>, Services) {
        let (run, host) = construct(source);
        let mut run = Execution::from_states(
            MockHostWorld {
                inner: run.world,
                effects: vec![],
                events: vec![],
                fail_effect: false,
                paid_failure: false,
                counters: None,
            },
            run.vm,
            run.states,
            run.global_ops,
            run.next_time,
        );
        run.allow_locked_features = true;
        (run, host)
    }
    fn fingerprint<W: SchedulerWorld>(run: &Execution<W>) -> Json {
        json!({"global":run.global_ops.to_bits(),"next":run.next_time.0,"stopped":run.stopped,
            "states":run.states.iter().map(|state| state.as_ref().map(|s| json!([
                s.drone_id,s.op_count.to_bits(),s.start_ops.to_bits(),s.last_consumed.to_bits(),s.awaited,
                s.active.current.map(|l|(l.module,l.node.index())),run.vm.heap.graph_shape(s.active.value).unwrap()
            ]))).collect::<Vec<_>>(),
            "return":run.return_value.map(|v|run.vm.heap.graph_shape(v).unwrap()),
            "error":run.failure.as_ref().map(|f|(&f.key,f.start,f.end))})
    }
    #[test]
    #[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
    fn mock_port_matches_world_each_timer_and_execute_boundary() {
        for source in [
            "quick_print(get_pos_x())\nmove(East)\nharvest()\nprint(get_time())\nquick_print(get_tick_count())\n",
            "def child():\n\tmove(North)\n\treturn [1, 2]\nh = spawn_drone(child)\nquick_print(wait_for(h))\nquick_print(has_finished(h))\n",
            "def child():\n\tclear()\n\tquick_print(num_drones())\nh = spawn_drone(child)\nfor i in range(500):\n\tpass\n",
            "for i in range(1000):\n\tx = i + 1\nquick_print(x)\n",
        ] {
            let (mut expected, mut h1) = construct(source);
            let (mut actual, mut h2) = mock(source);
            for epoch in 1..10000 {
                let goal = Duration(i64::MAX / 4);
                let a = expected
                    .world
                    .advance(goal, Some(expected.next_time), true)
                    .unwrap();
                let b = actual
                    .world
                    .inner
                    .advance(goal, Some(actual.next_time), true)
                    .unwrap();
                assert_eq!(a, b);
                if let Advance::Execute { budget } = a {
                    expected.execute(budget, &mut h1).unwrap();
                    let mut frame = PhaseFrame {
                        execute_epoch: epoch,
                        first: true,
                        target_time: actual.world.now() + budget,
                    };
                    loop {
                        let now = actual.world.now();
                        let plan = actual.vm_phase(frame, &mut h2).unwrap();
                        assert_eq!(actual.world.now(), now, "VM phase changed clock");
                        let committed = actual.commit_phase(plan.id, frame, &mut h2).unwrap();
                        if committed.decision != Decision::Continue {
                            break;
                        }
                        frame.first = false;
                    }
                }
                assert_eq!(fingerprint(&expected), fingerprint(&actual), "{source}");
                assert_eq!(
                    crate::verify_world::snapshot(&expected.world),
                    crate::verify_world::snapshot(&actual.world.inner)
                );
                assert_eq!(h1.output, h2.output);
                if expected.stopped {
                    break;
                }
            }
            assert!(actual.stopped, "{source}: {:?}", actual.failure);
            assert!(actual.world.events.contains(&"finish"));
            if source.contains("has_finished") {
                assert_eq!(
                    actual
                        .world
                        .events
                        .iter()
                        .filter(|&&event| event == "wait")
                        .count(),
                    2,
                    "only wait_for attach/wake are wait transitions; has_finished is a query"
                );
            }
        }
    }
    #[test]
    #[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
    fn plans_pause_stop_epoch_and_horizon_are_checked() {
        let (mut run, mut host) = mock("for i in range(1000):\n\tget_pos_x()\n");
        let mut frame = PhaseFrame {
            execute_epoch: 1,
            first: true,
            target_time: Duration(1_000_000_000),
        };
        let plan = run.vm_phase(frame, &mut host).unwrap();
        assert!(run.world.effects.is_empty());
        assert!(run.vm_phase(frame, &mut host).is_err());
        assert!(run.commit_phase(plan.id + 1, frame, &mut host).is_err());
        let c = run.commit_phase(plan.id, frame, &mut host).unwrap();
        assert_eq!(c.decision, Decision::Continue);
        assert!(run.commit_phase(plan.id, frame, &mut host).is_err());
        frame.first = false;
        frame.target_time = Duration(i64::MAX / 4);
        let second = run.vm_phase(frame, &mut host).unwrap();
        assert_eq!(plan.target_ops.to_bits(), second.target_ops.to_bits());
        run.world.inner.clock.paused = true;
        let n = run.world.effects.len();
        assert_eq!(
            run.commit_phase(second.id, frame, &mut host)
                .unwrap()
                .decision,
            Decision::Pause
        );
        assert_eq!(run.world.effects.len(), n);
        run.world.inner.clock.paused = false;
        frame.first = true;
        assert!(run.vm_phase(frame, &mut host).is_err());
        frame.execute_epoch = 2;
        let third = run.vm_phase(frame, &mut host).unwrap();
        run.stop().unwrap();
        run.stop().unwrap();
        assert!(run.commit_phase(third.id, frame, &mut host).is_err());
        assert_eq!(
            run.world.events.iter().filter(|e| **e == "finish").count(),
            1
        );
    }
    #[test]
    #[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
    fn callback_fault_is_not_completion_or_retriable_effect() {
        let (mut run, mut host) = mock("move(East)\n");
        run.world.fail_effect = true;
        let frame = PhaseFrame {
            execute_epoch: 1,
            first: true,
            target_time: Duration(1_000_000_000),
        };
        let plan = run.vm_phase(frame, &mut host).unwrap();
        assert_eq!(
            run.commit_phase(plan.id, frame, &mut host)
                .unwrap()
                .decision,
            Decision::Fault
        );
        assert!(run.failure.is_none());
        assert!(!run.stopped);
        assert!(run.commit_phase(plan.id, frame, &mut host).is_err());
        assert_eq!(run.world.effects.len(), 1);
        assert!(run.states[0].as_ref().unwrap().request.is_some());
    }
    #[test]
    #[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
    fn paid_script_errors_keep_exact_native_counters_and_indices() {
        let (mut run, mut host) = mock("move(East)\n");
        run.world.paid_failure = true;
        let frame = PhaseFrame {
            execute_epoch: 1,
            first: true,
            target_time: Duration(1_000_000_000),
        };
        let plan = run.vm_phase(frame, &mut host).unwrap();
        assert_eq!(
            run.commit_phase(plan.id, frame, &mut host)
                .unwrap()
                .decision,
            Decision::Pause
        );
        assert!(run.native_fault.is_none());
        let failure = run.failure.as_ref().unwrap();
        assert_eq!(
            (&*failure.key, failure.start, failure.end),
            ("native_script_error", 42, 49)
        );
        let state = run.states[0].as_ref().unwrap();
        assert_eq!(state.op_count.to_bits(), 123.25f64.to_bits());
        assert_eq!(state.last_consumed.to_bits(), 123.25f64.to_bits());
        assert_eq!(run.world.effects.len(), 1);
        assert!(run.commit_phase(plan.id, frame, &mut host).is_err());
    }
}
