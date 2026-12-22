//! Stored growth state and its exact rescheduling boundaries. Entity callbacks
//! stay in the world so a completed pumpkin can replace itself during a grow.
use crate::{
    numeric::{Duration, growth_factor},
    stock::math_min,
    world::{Clock, TimerId},
};

#[derive(Clone, Debug)]
pub struct Growth {
    pub grown: bool,
    pub grow_time: Duration,
    pub previous_factor: f64,
    pub grow_start: Duration,
    pub grown_percent: f64,
    pub random_factor: f32,
    pub timer: Option<TimerId>,
    pub weird: bool,
    pub goo_index: i32,
}

impl Default for Growth {
    fn default() -> Self {
        Self {
            grown: false,
            grow_time: Duration(0),
            previous_factor: 1.0,
            grow_start: Duration(0),
            grown_percent: 0.0,
            random_factor: 0.0,
            timer: None,
            weird: false,
            goo_index: 0,
        }
    }
}

impl Growth {
    pub fn percent(&self, now: Duration) -> f64 {
        if self.grown {
            1.0
        } else {
            self.grown_percent + (now - self.grow_start).ratio(self.grow_time)
        }
    }
    pub fn stop<E>(&mut self, clock: &mut Clock<E>) {
        if !self.grown {
            if let Some(timer) = self.timer {
                clock.stop(timer);
            }
            if self.grow_time.0 > 0 {
                self.grown_percent += (clock.now - self.grow_start).ratio(self.grow_time);
            }
        }
    }
    /// `stop` for a plant that will not be looked at again.
    #[inline]
    pub fn end<E>(&self, clock: &mut Clock<E>) {
        if !self.grown
            && let Some(timer) = self.timer
        {
            clock.stop(timer);
        }
    }
    #[inline]
    fn time(mean: f32, factor: f64, random_factor: f32) -> Duration {
        Duration::from_seconds(factor * mean as f64 * random_factor as f64)
    }
    #[inline]
    pub fn duration(&mut self, mean: f32, factor: f64) -> Duration {
        self.previous_factor = factor;
        Self::time(mean, factor, self.random_factor)
    }
    /// Returns true when the original method invokes Grow synchronously.
    pub fn schedule<E>(&mut self, mean: f32, factor: f64, clock: &mut Clock<E>, event: E) -> bool {
        if self.grown {
            return false;
        }
        self.stop(clock);
        self.grow_time = self.duration(mean, factor);
        self.grow_start = clock.now;
        let remaining = self.grow_time * (1.0 - self.grown_percent);
        if remaining.0 == 0 {
            self.grown = true;
            return true;
        }
        self.timer = Some(clock.schedule_deferred(event, remaining));
        false
    }
    /// Growth from the beginning. It is grown at once if it takes no time.
    #[inline(always)]
    pub fn start<E>(
        sample: f64,
        deviation: f32,
        mean: f32,
        factor: f64,
        clock: &mut Clock<E>,
        event: E,
    ) -> Self {
        let random_factor = growth_factor(sample, deviation);
        let time = Self::time(mean, factor, random_factor);
        let grown = time.0 == 0;
        Self {
            grown,
            grow_time: time,
            previous_factor: factor,
            grow_start: clock.now,
            grown_percent: 0.0,
            random_factor,
            timer: (!grown).then(|| clock.schedule_deferred(event, time)),
            weird: false,
            goo_index: 0,
        }
    }
    pub fn restart<E>(
        &mut self,
        sample: f64,
        deviation: f32,
        mean: f32,
        factor: f64,
        clock: &mut Clock<E>,
        event: E,
    ) -> bool {
        self.grown = false;
        self.grow_start = clock.now;
        self.grown_percent = 0.0;
        self.random_factor = growth_factor(sample, deviation);
        let time = self.duration(mean, factor);
        self.grow_time = time;
        if let Some(timer) = self.timer.take() {
            clock.stop(timer);
        }
        if time.0 == 0 {
            self.grown = true;
            return true;
        }
        self.timer = Some(clock.schedule_deferred(event, time));
        false
    }
    pub fn fertilize<E>(
        &mut self,
        number: i32,
        mean: f32,
        factor: f64,
        clock: &mut Clock<E>,
        event: E,
    ) -> bool {
        self.weird = true;
        if self.grown {
            return false;
        }
        self.stop(clock);
        let duration = self.duration(mean, factor);
        self.grown_percent = math_min(
            self.grown_percent
                + Duration::from_seconds(number.wrapping_mul(2) as f64).ratio(duration),
            1.0,
        );
        // The native path calls StopGrowing again without resetting grow_start
        // in the first call. Preserve both accumulations rather than merging.
        self.schedule(mean, factor, clock, event)
    }
    pub fn instagrow<E>(&mut self, clock: &mut Clock<E>) -> bool {
        if self.grown {
            return false;
        }
        self.stop(clock);
        self.grown_percent = 1.0;
        self.grown = true;
        true
    }
}

pub fn upgrade_multiplier(level: i32) -> f64 {
    1_i32.wrapping_shl(level.wrapping_sub(1) as u32).max(1) as f64
}

pub fn planting_multiplier(level: i32) -> f64 {
    1_i32
        .wrapping_shl(level.wrapping_sub(1).max(0) as u32)
        .max(1) as f64
}

pub fn yield_factor(
    level: i32,
    harvest_factor: i32,
    companion: bool,
    polyculture: i32,
    ground_multiplier: f32,
) -> f64 {
    let base = (1_i32.wrapping_shl(level.wrapping_sub(1) as u32).max(1))
        .wrapping_mul(harvest_factor) as f64;
    let companion_factor = if companion {
        5_i32.wrapping_shl(polyculture as u32)
    } else {
        1
    };
    base * companion_factor as f64 * ground_multiplier as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn starting_is_restarting_what_never_grew() {
        for (sample, mean, factor) in [(0.0, 5.0, 1.0), (0.7, 0.5, 0.2), (0.3, 1e-10, 1.0)] {
            let (mut first, mut second) = (Clock::new(), Clock::new());
            for clock in [&mut first, &mut second] {
                clock.set_defer_enabled(true);
                clock.now = Duration(77);
            }
            let started = Growth::start(sample, 0.2, mean, factor, &mut first, 1);
            let mut restarted = Growth::default();
            let grown = restarted.restart(sample, 0.2, mean, factor, &mut second, 1);
            assert_eq!(started.grown, grown);
            assert_eq!(format!("{started:?}"), format!("{restarted:?}"));
            assert_eq!(first.next_timer_time(), second.next_timer_time());
        }
    }
    #[test]
    fn changing_water_keeps_elapsed_progress_and_truncation() {
        let mut clock = Clock::new();
        let mut growth = Growth::default();
        growth.restart(0.5, 0.2, 10.0, 1.0, &mut clock, 1);
        clock.now = Duration::from_seconds(2.0);
        growth.schedule(10.0, 0.5, &mut clock, 2);
        assert_eq!(growth.grown_percent, 0.2);
        assert_eq!(growth.grow_time, Duration::from_seconds(5.0));
        assert_eq!(clock.next_timer_time(), Some(Duration::from_seconds(6.0)));
    }
}
