use crate::{
    runtime::Execution,
    surface::{Kind, World},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Idle,
    Running,
    Finished,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourcePosition {
    pub start_utf16: usize,
    pub end_utf16: usize,
    pub line: usize,
    pub column_utf16: usize,
    pub source_line: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackFrame {
    pub module: String,
    pub function: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorView {
    pub key: String,
    pub module: Option<String>,
    pub position: Option<SourcePosition>,
    pub drone: Option<usize>,
    pub stack: Vec<StackFrame>,
}

impl ErrorView {
    pub(super) fn message(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            module: None,
            position: None,
            drone: None,
            stack: vec![],
        }
    }

    pub(super) fn runtime(execution: &Execution) -> Option<Self> {
        let error = execution
            .failure
            .as_ref()
            .or(execution.native_fault.as_ref())?;
        let mut view = Self::message(&error.key);
        view.drone = Some(error.drone);
        if let Some(location) = error.location {
            let code = &execution.vm.codes[location.module as usize];
            let node = &code.program.nodes[location.node];
            view.module = Some(code.name.to_string());
            view.position = Some(position(
                &execution.vm.sources[&*code.name],
                if error.start >= 0 {
                    error.start
                } else {
                    node.start
                },
                if error.end >= 0 { error.end } else { node.end },
            ));
        }
        if let Some(state) = execution.states().get(error.drone).and_then(Option::as_ref) {
            for scope in &state.active.calls {
                let scope = &execution.vm.scopes[*scope as usize];
                if let Some(location) = scope.function {
                    let code = &execution.vm.codes[location.module as usize];
                    let node = &code.program.nodes[location.node];
                    let function = if let crate::ast::Form::Function { name, .. } = &node.form {
                        name.clone()
                    } else {
                        String::new()
                    };
                    view.stack.push(StackFrame {
                        module: code.name.to_string(),
                        function,
                    });
                }
            }
        }
        Some(view)
    }
}

pub(super) fn position(source: &[u16], start: i32, end: i32) -> SourcePosition {
    let start = (start.max(0) as usize).min(source.len());
    let end = (end.max(start as i32) as usize).min(source.len());
    let line = source[..start].iter().filter(|unit| **unit == 10).count() + 1;
    let line_start = source[..start]
        .iter()
        .rposition(|unit| *unit == 10)
        .map_or(0, |i| i + 1);
    let line_end = source[start..]
        .iter()
        .position(|unit| *unit == 10)
        .map_or(source.len(), |i| i + start);
    SourcePosition {
        start_utf16: start,
        end_utf16: end,
        line,
        column_utf16: start - line_start + 1,
        source_line: String::from_utf16_lossy(&source[line_start..line_end]),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct View {
    pub time_ns: u64,
    pub executing: bool,
    pub error: Option<ErrorView>,
    pub goal_met: bool,
    pub width: i32,
    pub height: i32,
    /// Row-major: index = y * width + x; origin is the southwest corner.
    pub cells: Vec<CellView>,
    pub main_drone: usize,
    pub drones: Vec<DroneView>,
    pub items: Vec<(String, f64)>,
    pub unlocks: Vec<(String, i32)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CellView {
    pub ground: String,
    pub entity: Option<EntityView>,
    pub water: f64,
    pub depth: i32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EntityView {
    pub name: String,
    pub growth: f32,
    pub grown: bool,
    /// Measured variant: petals, cactus number, pumpkin number, or bamboo height.
    pub variant: i32,
    /// Mesh index for flowers/cacti/pumpkins, flower level for bamboo, wall mask for mazes.
    pub appearance: i32,
    pub pyramid_size: i32,
    pub companion: Option<CompanionView>,
    pub orientation: u8,
    pub goo_index: Option<i32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompanionView {
    pub entity: String,
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroneView {
    pub id: usize,
    pub x: i32,
    pub y: i32,
    pub depth: i32,
    pub hat: String,
    pub flight_height: i32,
    pub digging_remaining_ns: i64,
}

pub(super) fn snapshot(
    world: &World,
    status: &Status,
    error: Option<ErrorView>,
    goal_met: bool,
) -> View {
    View {
        time_ns: world.clock.now.0.max(0) as u64,
        executing: *status == Status::Running,
        error,
        goal_met,
        width: world.size.width,
        height: world.size.height,
        cells: world
            .cells
            .iter()
            .map(|cell| CellView {
                ground: cell.ground.to_string(),
                water: cell.water,
                depth: cell.depth,
                entity: cell.entity.and_then(|id| world.entity(id)).map(|entity| {
                    let grown = entity.growth.as_ref().is_none_or(|growth| growth.grown);
                    let growth = entity.growth.as_ref().map_or(1.0, |growth| {
                        let percent = growth.percent(world.clock.now);
                        if percent.is_finite() {
                            percent.clamp(0.0, 1.0) as f32
                        } else {
                            f32::from(grown)
                        }
                    });
                    let variant = match entity.kind {
                        Kind::Sunflower { number, .. }
                        | Kind::Cactus { number, .. }
                        | Kind::Pumpkin { number } => number,
                        Kind::Bamboo { height, .. } => height,
                        _ => 0,
                    };
                    let appearance = match entity.kind {
                        Kind::Sunflower { number, .. } => number - 7,
                        Kind::Cactus { number, .. } => {
                            number
                                + if world.harvestable(entity.id) && !world.cactus_sorted(entity.id)
                                {
                                    10
                                } else {
                                    0
                                }
                        }
                        Kind::Pumpkin { .. } => world.pumpkin_mesh(entity),
                        Kind::Bamboo { flowers, next, .. } => flowers[next],
                        Kind::Hedge { walls, corner, .. }
                        | Kind::Treasure { walls, corner, .. } => {
                            walls.into_iter().enumerate().fold(0, |mask, (side, wall)| {
                                if wall
                                    && (side < 2
                                        || entity.position.x == corner.x
                                        || entity.position.y == corner.y)
                                {
                                    mask | (1 << side)
                                } else {
                                    mask
                                }
                            })
                        }
                        _ => 0,
                    };
                    EntityView {
                        appearance,
                        pyramid_size: if let Kind::Sunflower { pyramid_size, .. } = entity.kind {
                            pyramid_size
                        } else {
                            0
                        },
                        name: world.entity_def(entity).name.clone(),
                        growth,
                        grown,
                        variant,
                        orientation: entity.orientation as u8,
                        goo_index: entity
                            .growth
                            .as_ref()
                            .and_then(|growth| growth.weird.then_some(growth.goo_index)),
                        companion: entity
                            .companion
                            .as_ref()
                            .map(|(def_id, pos)| CompanionView {
                                entity: world.def(*def_id).name.clone(),
                                x: pos.x,
                                y: pos.y,
                            }),
                    }
                }),
            })
            .collect(),
        main_drone: world.main_drone,
        drones: world
            .drones
            .iter()
            .flatten()
            .map(|drone| DroneView {
                id: drone.id,
                x: drone.position.x,
                y: drone.position.y,
                depth: drone.depth,
                hat: drone.hat.to_string(),
                flight_height: drone.flight_height,
                digging_remaining_ns: drone.digging_remaining(world.clock.now).0,
            })
            .collect(),
        items: world
            .catalogue
            .items
            .iter()
            .map(|item| (item.name.clone(), world.stock.items[item.id]))
            .collect(),
        unlocks: world
            .unlocks
            .entries()
            .map(|(name, level)| (name.to_owned(), level))
            .collect(),
    }
}
