use crate::name::Name;
use crate::numeric::Duration;
use crate::world::Position;

#[derive(Clone, Debug)]
pub struct Drone {
    pub id: usize,
    pub position: Position,
    pub depth: i32,
    pub flight_height: i32,
    pub hat: Name,
    pub default_hat: bool,
    pub digging_end: Duration,
}

impl Drone {
    pub fn new(id: usize, position: Position, depth: i32) -> Self {
        Self {
            id,
            position,
            depth,
            flight_height: 1,
            hat: Name::STRAW_HAT,
            default_hat: true,
            digging_end: Duration(0),
        }
    }
    pub fn digging_remaining(&self, now: Duration) -> Duration {
        if self.digging_end > now {
            self.digging_end - now
        } else {
            Duration(0)
        }
    }
}
