//! Differential tests of the two execution engines: random scripts must have
//! the same result, output and final world on both. Set TFWR_LIVE_ASSETS to a
//! local asset bundle; TFWR_ENGINE_SCRIPTS sets how many scripts to try.
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use tfwr_sim::{
    assets::Catalogue,
    run::{self, Engine, Patience, Preparation, Prepared},
    vm::CodeCache,
};

/// An empty name is a simulation with random items and unlocks.
const BOARDS: &[&str] = &[
    "",
    "",
    "",
    "fastest_reset",
    "cactus",
    "sunflowers",
    "pumpkins",
    "carrots",
    "wood",
    "hay",
    "maze",
    "dinosaur",
    "cactus_single",
    "sunflowers_single",
    "maze_single",
    "hay_single",
    "dynamite",
    "dynamite_single",
];

/// Writes a random script that mostly runs without errors.
struct Script {
    random: u64,
    text: String,
    indent: usize,
    /// Number variables in reach.
    numbers: Vec<String>,
    lists: Vec<String>,
    dicts: Vec<String>,
    /// Functions defined so far, with their parameter counts.
    functions: Vec<(String, usize)>,
    names: usize,
    loops: usize,
    in_function: bool,
    mining: bool,
    /// Percent of actions that make a maze.
    mazes: u64,
    blocks: usize,
}
impl Script {
    fn below(&mut self, bound: u64) -> u64 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 7;
        self.random ^= self.random << 17;
        (self.random >> 11) % bound
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    fn pick(&mut self, choices: &[&str]) -> String {
        choices[self.below(choices.len() as u64) as usize].into()
    }
    fn name(&mut self, kind: &str) -> String {
        self.names += 1;
        format!("{kind}{}", self.names)
    }
    fn line(&mut self, text: &str) {
        for _ in 0..self.indent {
            self.text.push('\t');
        }
        self.text.push_str(text);
        self.text.push('\n');
    }
    fn any(&mut self, names: fn(&Self) -> &Vec<String>) -> Option<String> {
        let count = names(self).len();
        (count > 0).then(|| {
            let index = self.below(count as u64) as usize;
            names(self)[index].clone()
        })
    }
    fn direction(&mut self) -> String {
        self.pick(&["North", "East", "South", "West"])
    }
    fn entity(&mut self) -> String {
        let name = self.pick(&[
            "Grass",
            "Bush",
            "Tree",
            "Carrot",
            "Pumpkin",
            "Sunflower",
            "Cactus",
            "Cactus",
            "Pumpkin",
        ]);
        format!("Entities.{name}")
    }
    fn item(&mut self) -> String {
        let name = self.pick(&[
            "Hay",
            "Wood",
            "Carrot",
            "Power",
            "Water",
            "Fertilizer",
            "Cactus",
        ]);
        format!("Items.{name}")
    }
    fn number(&mut self, depth: usize) -> String {
        if depth == 0 || self.chance(35) {
            return match self.any(|script| &script.numbers) {
                Some(name) if self.chance(65) => name,
                _ => self.below(12).to_string(),
            };
        }
        match self.below(17) {
            0..=3 => {
                let (a, op, b) = (
                    self.number(depth - 1),
                    self.pick(&["+", "-", "*"]),
                    self.number(depth - 1),
                );
                format!("({a} {op} {b})")
            }
            4 => {
                let (a, op) = (self.number(depth - 1), self.pick(&["//", "%", "/"]));
                format!("({a} {op} {})", self.below(7) + 1)
            }
            5 => format!("abs({})", self.number(depth - 1)),
            6 => format!(
                "{}({}, {})",
                self.pick(&["min", "max"]),
                self.number(depth - 1),
                self.number(depth - 1)
            ),
            7 => format!("num_items({})", self.item()),
            8 => self.pick(&["get_pos_x()", "get_pos_y()", "get_world_size()"]),
            9 => self.pick(&[
                "num_drones()",
                "max_drones()",
                "get_tick_count()",
                "get_water()",
            ]),
            10 => format!("(random() * {} // 1)", self.below(9) + 1),
            11 => match self.any(|script| &script.lists) {
                Some(list) => format!("len({list})"),
                None => "3".into(),
            },
            12 => match self.any(|script| &script.lists) {
                Some(list) => format!("{list}[{}]", self.below(3)),
                None => "-2".into(),
            },
            13 => format!("-{}", self.number(depth - 1)),
            14 if !self.functions.is_empty() => self.call(depth - 1),
            15 => "(get_time() * 1000 // 1 % 97)".into(),
            _ => self.below(1000).to_string(),
        }
    }
    fn call(&mut self, depth: usize) -> String {
        let index = self.below(self.functions.len() as u64) as usize;
        let (name, count) = self.functions[index].clone();
        let arguments: Vec<_> = (0..count).map(|_| self.number(depth)).collect();
        format!("{name}({})", arguments.join(", "))
    }
    fn truth(&mut self, depth: usize) -> String {
        match self.below(if depth == 0 { 8 } else { 12 }) {
            0..=3 => {
                let a = self.number(depth.min(1));
                let op = self.pick(&["<", ">", "<=", ">=", "==", "!="]);
                format!("{a} {op} {}", self.number(depth.min(1)))
            }
            4 => "can_harvest()".into(),
            5 => format!("can_move({})", self.direction()),
            6 => format!("get_entity_type() == {}", self.entity()),
            7 => format!(
                "get_ground_type() != Grounds.{}",
                self.pick(&["Soil", "Grassland"])
            ),
            8 => format!("not ({})", self.truth(depth - 1)),
            9 => {
                let a = self.truth(depth - 1);
                let op = self.pick(&["and", "or"]);
                format!("({a}) {op} ({})", self.truth(depth - 1))
            }
            10 => match self.any(|script| &script.lists) {
                Some(list) => {
                    let value = self.number(0);
                    format!("{value} {} {list}", self.pick(&["in", "not in"]))
                }
                None => "True".into(),
            },
            _ => match self.any(|script| &script.dicts) {
                Some(dict) => format!("{} in {dict}", self.number(0)),
                None => "False".into(),
            },
        }
    }
    /// Makes a maze under the drone and visits some of it.
    fn maze(&mut self) {
        self.line("plant(Entities.Bush)");
        let amount = self.pick(&["1", "2", "32", "64", "96", "128", "256", "512", "1024"]);
        self.line(&format!("use_item(Items.Weird_Substance, {amount})"));
        for _ in 0..self.below(4) {
            let direction = self.direction();
            match self.below(6) {
                0 => self.line("quick_print(measure(), get_entity_type(), can_harvest())"),
                1 => {
                    self.line("if get_entity_type() == Entities.Treasure:");
                    let act = self.pick(&[
                        "harvest()",
                        "quick_print(use_item(Items.Weird_Substance, 1024))",
                    ]);
                    self.line(&format!("\t{act}"));
                }
                2 => {
                    self.line("for i in range(30):");
                    self.line(&format!("\tif not move({direction}):"));
                    self.line("\t\tbreak");
                    self.line("\tif measure() == (get_pos_x(), get_pos_y()):");
                    self.line("\t\tharvest()");
                }
                3 => self.line(&format!("quick_print(can_move({direction}))")),
                4 => self.line("quick_print(get_companion(), get_water())"),
                _ => self.action(),
            }
        }
        if self.chance(60) {
            self.line("harvest()");
        }
    }
    fn action(&mut self) {
        let mazes = self.mazes;
        if self.chance(mazes) {
            return self.maze();
        }
        if self.chance(2) {
            let text = match self.below(6) {
                0 => "clear()".into(),
                // During another drone's dig this can stop the clock for good.
                1 if !self.mining => format!("set_execution_speed({})", self.below(20)),
                2 => {
                    // One that no farm can have sends the drones home too.
                    let size = [self.below(12) + 2, 40][usize::from(self.below(4) == 0)];
                    format!("set_world_size({size})")
                }
                3 => format!(
                    "unlock(Unlocks.{})",
                    self.pick(&["Speed", "Expand", "Plant"])
                ),
                4 => "print(1)".into(),
                _ => "change_hat(Hats.Straw_Hat)".into(),
            };
            return self.line(&text);
        }
        let text = match self.below(if self.mining { 20 } else { 17 }) {
            0..=4 => format!("move({})", self.direction()),
            5 | 6 => "harvest()".into(),
            7 => "till()".into(),
            8..=10 => format!("plant({})", self.entity()),
            11 => format!(
                "use_item(Items.{})",
                self.pick(&["Water", "Fertilizer", "Weird_Substance"])
            ),
            12 => format!("swap({})", self.direction()),
            13 => "measure()".into(),
            14 => "get_companion()".into(),
            15 => self.pick(&["do_a_flip()", "pet_the_piggy()", "tap()"]),
            16 => format!("quick_print({})", self.number(1)),
            17 => "dig()".into(),
            18 => self.pick(&["get_hardness()", "get_stability()", "prospect_iron()"]),
            _ => format!("push({})", self.direction()),
        };
        self.line(&text);
    }
    fn body(&mut self, size: u64) {
        self.indent += 1;
        let kept = (self.numbers.len(), self.lists.len(), self.dicts.len());
        let functions = self.functions.len();
        let before = self.text.len();
        for _ in 0..self.below(size) + 1 {
            self.statement();
        }
        if self.text.len() == before {
            self.line("pass");
        }
        // Names first assigned in a branch may be unassigned after it.
        self.numbers.truncate(kept.0);
        self.lists.truncate(kept.1);
        self.dicts.truncate(kept.2);
        self.functions.truncate(functions);
        self.indent -= 1;
    }
    fn statement(&mut self) {
        self.blocks += 1;
        let deep = self.indent > 4 || self.blocks > 120;
        match self.below(if deep { 22 } else { 34 }) {
            0..=6 => self.action(),
            7..=9 => {
                let value = self.number(2);
                let name = self.name("n");
                self.line(&format!("{name} = {value}"));
                self.numbers.push(name);
            }
            10..=12 => {
                if let Some(name) = self.any(|script| &script.numbers)
                    && !name.starts_with('i')
                {
                    let op = self.pick(&["+=", "-=", "=", "="]);
                    let value = self.number(2);
                    self.line(&format!("{name} {op} {value} % 1000"));
                }
            }
            13 => {
                let values: Vec<_> = (0..3 + self.below(3)).map(|_| self.number(1)).collect();
                let name = self.name("l");
                self.line(&format!("{name} = [{}]", values.join(", ")));
                self.lists.push(name);
            }
            14 => {
                let (a, b) = (self.number(0), self.number(1));
                let name = self.name("d");
                self.line(&format!(
                    "{name} = {{{a}: {b}, \"k\": {a}, (1, {a}): [{b}]}}"
                ));
                self.dicts.push(name);
            }
            15 | 16 => {
                if let Some(list) = self.any(|script| &script.lists) {
                    let value = self.number(1);
                    let text = match self.below(4) {
                        0 => format!("{list}.append({value})"),
                        1 => format!("{list}.insert(1, {value})"),
                        2 => format!("{list}[{}] = {value}", self.below(3)),
                        _ => format!("{list}[{}] += {value}", self.below(3)),
                    };
                    self.line(&text);
                }
            }
            17 => {
                if let Some(dict) = self.any(|script| &script.dicts) {
                    let (key, value) = (self.number(0), self.number(1));
                    self.line(&format!("{dict}[{key}] = {value}"));
                }
            }
            18 => {
                let (a, b) = (self.name("n"), self.name("n"));
                let (x, y) = (self.number(1), self.number(1));
                self.line(&format!("{a}, {b} = {x}, {y}"));
                self.numbers.extend([a, b]);
            }
            19 => {
                let value = self.number(1);
                let list = self.any(|script| &script.lists).unwrap_or("0".into());
                self.line(&format!("quick_print({value}, {list})"));
            }
            20 => {
                if !self.functions.is_empty() {
                    let call = self.call(1);
                    self.line(&call);
                }
            }
            21 => {
                if self.in_function && self.chance(30) {
                    let value = self.number(1);
                    self.line(&format!("return {value}"));
                } else {
                    self.line("pass");
                }
            }
            22..=24 => {
                let truth = self.truth(2);
                self.line(&format!("if {truth}:"));
                self.body(3);
                if self.chance(30) {
                    let truth = self.truth(1);
                    self.line(&format!("elif {truth}:"));
                    self.body(2);
                }
                if self.chance(40) {
                    self.line("else:");
                    self.body(3);
                }
            }
            25..=27 => self.repeat(),
            28 => self.poll(),
            29..=31 => self.spawn(),
            32 => self.function(),
            _ => self.action(),
        }
    }
    fn repeat(&mut self) {
        let name = self.name("i");
        self.loops += 1;
        let most = if self.loops > 2 { 4 } else { 12 };
        let count = self.below(most) + 1;
        match self.below(6) {
            0 | 1 => {
                let truth = self.truth(1);
                self.line(&format!("{name} = 0"));
                self.line(&format!("while {name} < {count}:"));
                self.indent += 1;
                self.line(&format!("{name} += 1"));
                if self.chance(30) {
                    self.line(&format!("if {truth}:"));
                    let leave = self.pick(&["break", "continue"]);
                    self.line(&format!("\t{leave}"));
                }
                self.indent -= 1;
                self.numbers.push(name);
            }
            2 => match self.any(|script| &script.dicts) {
                Some(dict) => {
                    self.line(&format!("for {name} in {dict}:"));
                    self.line("\tdo_a_flip()");
                    self.loops -= 1;
                    return;
                }
                None => {
                    self.line(&format!("for {name} in range({count}, 0, -1):"));
                    self.numbers.push(name);
                }
            },
            3 => {
                self.line(&format!("for {name} in [{count}, 2, 7]:"));
                self.numbers.push(name);
            }
            _ => {
                self.line(&format!("for {name} in range({count}):"));
                self.numbers.push(name);
            }
        }
        self.body(4);
        self.numbers.pop();
        self.loops -= 1;
    }
    /// Waits on something other drones change.
    fn poll(&mut self) {
        let name = self.name("i");
        let limit = self.below(400) + 3;
        self.line(&format!("{name} = 0"));
        let condition = match self.below(5) {
            0 => format!("num_items({}) < {}", self.item(), self.below(5000)),
            1 => "num_drones() > 1".into(),
            2 => "not can_harvest()".into(),
            3 => format!("get_pos_x() != {}", self.below(8)),
            _ => format!("get_time() < {}", self.below(9)),
        };
        self.line(&format!("while {condition} and {name} < {limit}:"));
        self.line(&format!("\t{name} += 1"));
        if self.chance(30) {
            self.indent += 1;
            self.action();
            self.indent -= 1;
        }
    }
    fn spawn(&mut self) {
        if self.functions.is_empty() {
            return self.function();
        }
        let index = self.below(self.functions.len() as u64) as usize;
        let (function, count) = self.functions[index].clone();
        let mut text = format!("spawn_drone({function}");
        for _ in 0..count {
            let argument = self.number(1);
            write!(text, ", {argument}").unwrap();
        }
        text.push(')');
        let handle = self.name("h");
        match self.below(4) {
            0 => self.line(&text),
            1 => {
                self.line(&format!("{handle} = {text}"));
                self.line(&format!("if {handle} != None:"));
                self.line(&format!("\tquick_print(wait_for({handle}))"));
            }
            2 => {
                self.line(&format!("{handle} = {text}"));
                self.action();
                self.line(&format!(
                    "while {handle} != None and not has_finished({handle}):"
                ));
                self.line("\tpass");
            }
            _ => {
                let many = self.below(9) + 2;
                self.line(&format!("{handle} = []"));
                self.line(&format!("for i in range({many}):"));
                self.line(&format!("\t{handle}.append({text})"));
                self.action();
                self.line(&format!("for i in {handle}:"));
                self.line("\tif i:");
                self.line("\t\tquick_print(i, wait_for(i))");
            }
        }
    }
    fn function(&mut self) {
        let name = self.name("f");
        let count = self.below(3) as usize;
        let parameters: Vec<_> = (0..count).map(|_| self.name("p")).collect();
        let kept = (self.numbers.clone(), self.lists.clone(), self.dicts.clone());
        let functions = self.functions.clone();
        let (in_function, loops) = (self.in_function, self.loops);
        self.line(&format!("def {name}({}):", parameters.join(", ")));
        self.numbers.retain(|name| !name.starts_with('i'));
        if self.indent == 0
            && self.chance(50)
            && let Some(number) = self.any(|script| &script.numbers)
        {
            self.line(&format!("\tglobal {number}"));
        }
        // Outer names are read-only here, so assign to others.
        let outer = std::mem::take(&mut self.numbers);
        self.numbers = parameters;
        if self.chance(60) {
            self.numbers
                .extend(outer.into_iter().map(|name| format!("({name})")));
        }
        self.in_function = true;
        self.loops = 1;
        self.body(6);
        let value = self.number(1);
        self.line(&format!("\treturn {value}"));
        (self.numbers, self.lists, self.dicts) = kept;
        self.functions = functions;
        (self.in_function, self.loops) = (in_function, loops);
        self.functions.push((name, count));
    }
    fn new(seed: u64, board: &str) -> Self {
        let mut script = Self {
            random: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            text: String::new(),
            indent: 0,
            numbers: vec![],
            lists: vec![],
            dicts: vec![],
            functions: vec![],
            names: 0,
            loops: 0,
            in_function: false,
            mining: board.starts_with("dynamite"),
            mazes: if board.starts_with("maze") { 30 } else { 3 },
            blocks: 0,
        };
        for _ in 0..8 {
            script.below(2);
        }
        script
    }
    /// Writes a script whose drones hand nested containers around, change them
    /// and return them. A box is `[list, dict of lists, (list, set)]`.
    fn trades(&mut self) {
        for name in ["g1", "g2"] {
            let text = self.new_box();
            self.line(&format!("{name} = {text}"));
        }
        self.line("g3 = [[1, 2], (3, [4]), {5: 6}]");
        self.line("handles = []");
        for name in ["w1", "w2"] {
            self.line(&format!("def {name}(a, b, hs, depth):"));
            self.indent += 1;
            if self.chance(50) {
                self.line("global g1");
            }
            if self.chance(50) {
                self.line("global handles");
                self.line("handles = hs");
            }
            let mut boxes = vec!["a".into(), "b".into(), "g1".into(), "g2".into()];
            for _ in 0..self.below(9) + 2 {
                self.trade(&mut boxes);
            }
            let (left, right) = (self.one_of(&boxes), self.one_of(&boxes));
            let text = match self.below(4) {
                0 | 1 => left,
                2 => format!("[{left}[0], {right}[1], {left}[2]]"),
                _ => format!("[{left}[0], {left}[1], ({right}[0], {right}[2][1])]"),
            };
            self.line(&format!("return {text}"));
            self.indent -= 1;
        }
        self.line("depth = 3");
        self.line("hs = handles");
        let mut boxes = vec!["g1".into(), "g2".into()];
        for _ in 0..self.below(14) + 6 {
            self.trade(&mut boxes);
        }
        self.line("quick_print(g1, g2, g3)");
    }
    fn one_of(&mut self, names: &[String]) -> String {
        names[self.below(names.len() as u64) as usize].clone()
    }
    fn new_box(&mut self) -> String {
        let (a, b) = (self.below(5), self.below(40));
        match self.below(3) {
            0 => format!("[[{a}, 2, {b}], {{1: [{a}], {b}: [2, {b}]}}, ([], set([{b}, {a}, 9])))]")
                .replace(")))]", "))]"),
            1 => format!("[[], {{1: []}}, ([{b}], {{{a}, 3}})]"),
            _ => format!("[list([{a}, {b}]), {{1: [5], 2: []}}, ([1, {a}], set())]"),
        }
    }
    fn trade(&mut self, boxes: &mut Vec<String>) {
        let (one, two) = (self.one_of(boxes), self.one_of(boxes));
        let n = self.below(40);
        let text = match self.below(26) {
            0 => format!("{one}[0].append({n})"),
            1 => format!("{one}[1][1].append({n})"),
            2 => format!("{one}[1][{n}] = [{n}]"),
            3 => format!("{one}[2][0].append({n})"),
            4 => format!("{one}[2][1].add({n})"),
            5 => {
                self.line(&format!("if {n} % 7 in {one}[2][1]:"));
                format!("\t{one}[2][1].remove({n} % 7)")
            }
            6 => {
                self.line(&format!("if len({one}[0]) > 1:"));
                format!("\t{one}[0].pop()")
            }
            7 => {
                self.line(&format!("if 2 in {one}[1]:"));
                format!("\t{one}[1].pop(2)")
            }
            8 => format!("{one}[0] = {two}[0]"),
            9 => format!("{one}[1][1] = {two}[2][0]"),
            10 => format!("{one}[2] = ({two}[0], {one}[2][1])"),
            11..=13 => {
                let name = self.name("b");
                let text = match self.below(4) {
                    0 => self.new_box(),
                    1 => format!("[{one}[0], {two}[1], {one}[2]]"),
                    2 => format!("[list({one}[0]), {one}[1], ({two}[0], set({two}[2][1]))]"),
                    _ => one,
                };
                self.line(&format!("{name} = {text}"));
                boxes.push(name);
                return;
            }
            14..=17 => {
                let handle = self.name("h");
                let function = self.pick(&["w1", "w2"]);
                self.line(&format!("{handle} = None"));
                self.line("if depth > 0:");
                self.line(&format!(
                    "\t{handle} = spawn_drone({function}, {one}, {two}, hs, depth - 1)"
                ));
                self.line(&format!("if {handle} != None:"));
                if self.chance(70) {
                    self.line(&format!("\ths.append({handle})"));
                }
                if self.chance(50) {
                    let target = self.one_of(boxes);
                    let name = self.name("b");
                    self.line(&format!("\t{target}[0] = wait_for({handle})[0]"));
                    self.line(&format!("{name} = {two}"));
                    self.line(&format!("if {handle} != None:"));
                    self.line(&format!("\t{name} = wait_for({handle})"));
                    boxes.push(name);
                    return;
                }
                "\tpass".into()
            }
            18..=20 => {
                let name = self.name("b");
                self.line(&format!("{name} = {one}"));
                self.line("if len(hs):");
                let index = if n.is_multiple_of(2) { "-1" } else { "0" };
                self.line(&format!("\tif has_finished(hs[{index}]):"));
                self.line(&format!("\t\t{name} = wait_for(hs[{index}])"));
                boxes.push(name);
                return;
            }
            21 => "g3[0].append(len(g3[0]))".into(),
            22 => format!("quick_print(g3, {one} == {two}, {one}[2][1])"),
            23 => format!("move({})", self.direction()),
            24 => "do_a_flip()".into(),
            _ => format!("quick_print({one}, {two})"),
        };
        self.line(&text);
    }
    /// Writes a script whose drones wait, in loops that change nothing, for
    /// what others do, for time and for growth.
    fn waits(&mut self) {
        self.line("begin = get_time()");
        self.line("n0 = 1");
        self.line("limits = [3, 40, 500]");
        self.line("handles = []");
        self.numbers.push("n0".into());
        self.line("def enough(item, base, more):");
        self.line("\treturn num_items(item) >= base + more");
        self.line("def late(when):");
        self.line("\treturn get_time() > when");
        self.line("def ready():");
        let truth = self.pick(&[
            "can_harvest()",
            "can_harvest() or get_water() > 0.5",
            "not can_move(North)",
            "get_entity_type() == None",
            "get_entity_type() != Entities.Grass and can_harvest()",
        ]);
        self.line(&format!("\tif {truth}:"));
        self.line("\t\treturn True");
        self.line("\treturn False");
        for name in ["w1", "w2", "w3"] {
            self.line(&format!("def {name}(a, b):"));
            self.indent += 1;
            let busy = self.chance(45);
            for _ in 0..self.below(4) + 1 {
                if busy || self.chance(25) {
                    let count = self.below(if busy { 12 } else { 3 }) + 1;
                    let loop_name = self.name("i");
                    self.line(&format!("for {loop_name} in range({count}):"));
                    self.indent += 1;
                    for _ in 0..self.below(4) + 1 {
                        self.action();
                    }
                    self.indent -= 1;
                }
                if !busy || self.chance(20) {
                    self.wait();
                }
            }
            let value = self.pick(&["a", "get_time()", "num_items(Items.Hay)", "None"]);
            self.line(&format!("return {value}"));
            self.indent -= 1;
        }
        let (many, index) = (self.below(14) + 1, self.below(3) + 1);
        self.line(&format!("for i in range({many}):"));
        self.line(&format!("\tspawn_drone(w{index}, i, 7)"));
        if self.chance(50) {
            self.flowers();
        }
        for _ in 0..self.below(5) + 1 {
            let index = self.below(3) + 1;
            match self.below(4) {
                0 => self.line(&format!("w{index}(1, 2)")),
                1 => self.line(&format!("handles.append(spawn_drone(w{index}, 1, 2))")),
                2 => self.wait(),
                _ => self.action(),
            }
        }
        self.line("quick_print(get_time(), get_tick_count(), num_drones())");
    }
    /// Drones that grow sunflowers: the first power sets the speed and begins
    /// a new power count.
    fn flowers(&mut self) {
        self.line("def flowers(count, way):");
        self.line("\tfor i in range(count):");
        self.line("\t\tif get_ground_type() != Grounds.Soil:");
        self.line("\t\t\ttill()");
        self.line("\t\tplant(Entities.Sunflower)");
        self.indent += 2;
        for _ in 0..self.below(3) {
            let text = self.pick(&[
                "use_item(Items.Fertilizer)",
                "use_item(Items.Water)",
                "measure()",
                "move(North)",
                "move(way)",
            ]);
            self.line(&text);
        }
        let text = self.pick(&[
            "while get_entity_type() != None and not can_harvest():",
            "while get_entity_type() != None and not ready():",
            "for wait in range(600):",
        ]);
        self.line(&text);
        self.line("\tpass");
        self.line("harvest()");
        self.line("move(way)");
        self.indent -= 2;
        let (drones, count, way) = (self.below(6), self.below(4) + 1, self.direction());
        self.line(&format!("for i in range({drones}):"));
        self.line(&format!("\tspawn_drone(flowers, {count}, {way})"));
        self.line(&format!("\tmove({way})"));
        self.line(&format!("flowers({count}, {way})"));
    }
    /// One loop that mostly changes nothing, and what comes after it.
    fn wait(&mut self) {
        let (item, base) = (self.item(), self.name("b"));
        let (now, amount) = (self.name("t"), self.name("m"));
        let more = self.pick(&["1", "0", "5", "60", "limits[2]", "a", "-3", "-40"]);
        let long = self.pick(&["0.02", "0.3", "1", "2.5", "4", "9"]);
        let direction = self.direction();
        self.line(&format!("{base} = num_items({item})"));
        self.line(&format!("{now} = get_time()"));
        self.line(&format!("{amount} = 0"));
        let compare = self.pick(&["<", "<=", ">", ">=", "==", "!="]);
        let mut truths = vec![];
        for _ in 0..self.below(2) + 1 {
            truths.push(match self.below(16) {
                0 | 1 => format!("num_items({item}) {compare} {base} + {more}"),
                2 => format!("num_items({item}) - {base} < {more}"),
                3 => format!("not enough({item}, {base}, {more})"),
                4 => "not ready()".into(),
                5 => "not can_harvest()".into(),
                6 => "get_water() < 0.4".into(),
                7 => format!("can_move({direction})"),
                8 => format!(
                    "get_entity_type() {} {}",
                    self.pick(&["==", "!="]),
                    self.entity()
                ),
                9 => format!("{base} + 2 > num_items({item})"),
                10 => format!("not num_items({item})"),
                11 => format!("{amount} {compare} {more}"),
                12 => "get_ground_type() == Grounds.Grassland".into(),
                13 => "num_drones() > 1".into(),
                14 => "len(handles) > 0 and not has_finished(handles[0])".into(),
                _ => "num_items(Items.Power) < 3".into(),
            });
        }
        let joined = truths.join(&self.pick(&[" and ", " or "]));
        let ends = [
            format!("get_time() < {now} + {long}"),
            format!("get_time() - {now} < {long}"),
            format!("{now} + {long} >= get_time()"),
            format!("not late({now} + {long})"),
        ];
        let end = ends[self.below(4) as usize].clone();
        let form = self.below(5);
        match form {
            0 => self.line(&format!("while {end} and ({joined}):")),
            1 => self.line(&format!("while ({joined}) and {end}:")),
            2 => self.line(&format!("while {end}:")),
            _ => self.line("while True:"),
        }
        self.indent += 1;
        for _ in 0..self.below(3) {
            match self.below(13) {
                0..=2 => self.line(&format!("{amount} = num_items({item})")),
                3 => self.line(&format!("{amount} = num_items({item}) - {base}")),
                4 => self.line(&format!("{amount} = get_time()")),
                5 => self.line(&format!("{amount} = abs(get_water())")),
                6 => self.line("ready()"),
                7 => self.line(&format!("{amount} += 1")),
                8 => self.line(&format!("{amount} = random()")),
                9 => {
                    self.line(&format!("if num_items({item}) {compare} {base} + {more}:"));
                    self.line("\tcan_harvest()");
                }
                10 => self.action(),
                11 => {
                    self.line("if num_drones() < 3:");
                    self.line("\tcan_harvest()");
                }
                _ => self.line("get_time()"),
            }
        }
        if form >= 2 {
            self.line(&format!("if {joined}:"));
            let leave = self.pick(&["break", "pass", "continue", "quick_print(1)"]);
            self.line(&format!("\t{leave}"));
        }
        if form > 2 {
            self.line(&format!("if not ({end}):"));
            self.line("\tbreak");
        } else {
            self.line("pass");
        }
        self.indent -= 1;
        self.line(&format!(
            "quick_print({amount}, {base}, get_time(), get_tick_count(), num_items({item}))"
        ));
        if self.chance(70) {
            self.action();
        }
    }
    fn generate(seed: u64, board: &str) -> String {
        let mut script = Self::new(seed, board);
        if script.chance(25) {
            script.trades();
            return script.text;
        }
        if script.chance(33) {
            script.waits();
            return script.text;
        }
        script.line("n0 = 1");
        script.numbers.push("n0".into());
        for _ in 0..script.below(14) + 4 {
            if script.blocks > 160 {
                break;
            }
            if script.chance(15) {
                script.function();
            } else {
                script.statement();
            }
        }
        script.text
    }
}

/// Items and unlocks of a simulation: mostly everything unlocked, and little
/// or no power.
fn start(catalogue: &Catalogue, script: &mut Script) -> (Json, Json) {
    let mut unlocks = vec![];
    let everything = script.chance(70);
    for (name, definition) in &catalogue.unlocks {
        if definition.enabled && (everything || script.chance(80)) {
            unlocks.push(name.clone());
            if definition.max_level > 1 {
                let level = if everything {
                    definition.max_level as u64
                } else {
                    script.below(definition.max_level as u64) + 1
                };
                unlocks.push(format!("{name}_{level}"));
            }
        }
    }
    let mut items = serde_json::Map::new();
    for name in [
        "hay",
        "wood",
        "carrot",
        "water",
        "fertilizer",
        "weird_substance",
        "power",
    ] {
        if script.chance(80) {
            let most = if name == "power" { 3 } else { 100_000 };
            items.insert(name.into(), json!(script.below(most)));
        }
    }
    (json!(items), json!(unlocks))
}
fn request(modules: &[(&str, &str)], board: &str, limit: u64) -> Json {
    let mut sources = serde_json::Map::new();
    let mut hashes = serde_json::Map::new();
    for (name, text) in modules {
        let hash: String = Sha256::digest(text.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        sources.insert((*name).into(), json!(text));
        hashes.insert((*name).into(), json!({"output_sha256": hash}));
    }
    let mut request = json!({
        "schema": "tfwr-rust-run-v1", "mode": "normal", "rng_policies": false,
        "entry": modules[0].0, "sources": sources, "seed": 1,
        "installed_dlcs": u32::from(board.starts_with("dynamite")),
        "max_simulated_ns": limit,
        "compiler_manifest": {
            "mode": "normal", "entry": modules[0].0, "rng_references": [], "modules": hashes,
        },
    });
    if !board.is_empty() {
        request["leaderboard"] = json!(board);
    }
    request
}
fn catalogue() -> Arc<Catalogue> {
    let root = std::env::var_os("TFWR_LIVE_ASSETS")
        .map(PathBuf::from)
        .expect("TFWR_LIVE_ASSETS must point to data.json and binding.json");
    run::load_bundle(&root.join("data.json"), &root.join("binding.json")).unwrap()
}
fn prepare(catalogue: &Arc<Catalogue>, request: &Json) -> Box<Prepared> {
    match Prepared::prepare_value(Arc::clone(catalogue), request).unwrap() {
        Preparation::Ready(prepared) => prepared,
        Preparation::ParseError(report) => panic!("{}", report["error"]),
    }
}
fn first_difference(path: &str, left: &Json, right: &Json) -> Option<String> {
    match (left, right) {
        (Json::Object(a), Json::Object(b)) => a
            .iter()
            .find_map(|(key, value)| first_difference(&format!("{path}.{key}"), value, &b[key])),
        (Json::Array(a), Json::Array(b)) if a.len() == b.len() => a
            .iter()
            .zip(b)
            .enumerate()
            .find_map(|(index, (a, b))| first_difference(&format!("{path}[{index}]"), a, b)),
        _ => (left != right).then(|| format!("{path}: fast {left}, reference {right}")),
    }
}
/// Whether a script ends by itself in time.
fn finishes(prepared: &Prepared, seed: i32) -> bool {
    prepared
        .inspect_seed(Engine::Reference, seed, &mut CodeCache::default())
        .is_ok_and(|run| run.is_some_and(|(report, _)| report["status"] == "finished"))
}
/// Compares both engines on one seed. Some(false) means the fast engine gave
/// up on a script that the reference finished.
fn compare(prepared: &Prepared, seed: i32) -> Result<Option<bool>, String> {
    let mut cache = CodeCache::default();
    let reference = prepared
        .inspect_seed(Engine::Plain, seed, &mut cache)?
        .unwrap();
    let fast = prepared.inspect_seed(Engine::Fast, seed, &mut CodeCache::default())?;
    let completed = matches!(
        reference.0["status"].as_str(),
        Some("finished" | "simulation_limit")
    );
    let Some(mut fast) = fast else {
        return Ok(completed.then_some(false));
    };
    let mut reference = reference;
    for row in [&mut fast.0, &mut reference.0] {
        row.as_object_mut().unwrap().remove("timing");
    }
    if let Some(difference) = first_difference("report", &fast.0, &reference.0)
        .or_else(|| first_difference("world", &fast.1, &reference.1))
    {
        return Err(difference);
    }
    Ok(Some(true))
}

/// Loops that end only when the caller stops waiting, with and without
/// simulated time passing.
#[test]
#[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
fn endless_scripts_are_abandoned() {
    let catalogue = catalogue();
    for (body, stopped) in [
        ("pass", false),
        ("quick_print(1)", false),
        ("x = 1", true),
        ("x = get_time()", true),
    ] {
        for engine in [Engine::Automatic, Engine::Reference] {
            let script = format!("while True:\n\t{body}\n");
            let mut request = request(&[("main", &script)], "hay_single", 0);
            request.as_object_mut().unwrap().remove("max_simulated_ns");
            let mut prepared = prepare(&catalogue, &request);
            prepared.set_patience(Patience {
                stop: Arc::new(AtomicBool::new(stopped)),
                time_ns: 60_000_000_000,
                lines: 10_000,
                reported: 5,
            });
            let (row, _) = prepared
                .inspect_seed(engine, 1, &mut CodeCache::default())
                .unwrap()
                .unwrap();
            assert_eq!(row["status"], "simulation_limit", "{body}");
            assert!(row["output"].as_array().unwrap().len() <= 5);
        }
    }
}

/// Drones that wait for each other and end at the same counter take more
/// rounds there than a window can number, while others are far ahead.
#[test]
#[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
fn chains_of_drones_that_end_together_agree() {
    let script = "
def ahead(count, prints):
	def task():
		seen = 0
		for i in range(count):
			seen += get_pos_x() + get_pos_y()
			if prints:
				quick_print(i, seen, get_time())
			if can_harvest():
				harvest()
			move(East)
	return task
def chain(length, reads):
	def next():
		chain(length - 1, reads)
	if length == 0:
		for i in range(reads):
			get_pos_x()
		return
	wait_for(spawn_drone(next))
clear()
for i in range(6):
	spawn_drone(ahead(120 + i * 13, i % 3 == 2))
	move(North)
for i in range(40):
	wait_for(spawn_drone(chain, 6 + i % 12, i))
	quick_print(i, get_time(), get_tick_count())
";
    let prepared = prepare(
        &catalogue(),
        &request(&[("main", script)], "hay", 90_000_000_000),
    );
    for seed in 1..10 {
        assert_eq!(compare(&prepared, seed), Ok(Some(true)));
    }
}

/// Lists and dictionaries of drones' results that every later drone gets a
/// copy of, and a list that is handed from drone to drone, with changes to
/// parts of them on all sides.
#[test]
#[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
fn results_that_are_passed_on_agree() {
    let script = "
got = []
table = {}
state = [[0], [0]]
def make(k):
	seen = [len(got), len(str(got)), len(str(table))]
	if k % 9 == 4:
		got[k // 2][1].append(k)
		got[k // 3][0] = got[k // 2][1]
		quick_print(got[k // 2:k // 2 + 2])
	part = [k, k + 1]
	return [part, [k], {k: part}, (k, [k]), seen, part]
def step(state, k):
	state.append([k, k])
	if k % 7 == 3:
		state[k % len(state)].append(k)
		state.append(state[1])
	if k % 20 == 19:
		return [state[0], state[-1]] + state[k // 2:]
	return state
def look(state, k):
	state[k % len(state)].append(-k)
	return [state[0], state[k % len(state)]]
for k in range(150):
	new = wait_for(spawn_drone(make, k))
	got.append(new)
	if k % 11 == 5:
		new[0].append(k)
		quick_print(new, got[k // 2])
	if k % 30 == 29:
		got.append(got[k // 2])
	table[k * 7 % 13] = new[2]
	old = state
	state = wait_for(spawn_drone(step, state, k))
	if k % 13 == 6:
		old[0].append(k)
		pair = wait_for(spawn_drone(look, state, k))
		pair[0].append(k)
		quick_print(old, state, pair, wait_for(spawn_drone(look, pair, k)))
quick_print(got)
quick_print(table, state, get_time())
";
    let request = request(&[("main", script)], "hay", 90_000_000_000);
    let prepared = prepare(&catalogue(), &request);
    assert_eq!(compare(&prepared, 1), Ok(Some(true)));
}

/// Scripts that once went wrong in the fast engine alone, and why.
const MISTAKES: [(&str, &str); 13] = [
    // The farm keeps its size, but the drones go home.
    (
        "maze",
        "
def job():
	x = 0
	for i in range(20):
		if get_pos_x() > 0:
			x += 1
	quick_print(x)
move(East)
spawn_drone(job)
for i in range(3):
	pass
set_world_size(40)
",
    ),
    // The iterations that are waited out go another way than the last one.
    (
        "hay",
        "
def f(k):
	r = 0
	t = get_time() + k * 0.00005
	e = t + 0.2
	while get_time() < e:
		if get_time() > t:
			r = 1
		else:
			r = 2
		if num_items(Items.Hay) < 5:
			pass
	return r
for k in range(300):
	quick_print(k, f(k))
",
    ),
    // Containers that hold themselves cannot be shared.
    (
        "hay",
        "
a = {'id': 1}
b = {'id': 2, 'other': a}
a['other'] = b
c = []
c.append(c)
def g():
	return a['other']['id'] + len(c)
def f():
	return wait_for(spawn_drone(g))
for i in range(60):
	quick_print(wait_for(spawn_drone(f)))
",
    ),
    // Grounds in code that an earlier seed compiled.
    (
        "hay",
        "
d = {Grounds.Soil: 1, Grounds.Grassland: 2}
quick_print(d[Grounds.Soil])
",
    ),
    // Versions of ended drones, which nobody can ask for any more, and of one
    // that somebody can.
    (
        "hay",
        "
l = [1]
def f(n):
	l[0] = [n]
	l.append(n)
	return l
kept = spawn_drone(f, -1)
for i in range(30000):
	x = wait_for(spawn_drone(f, i))
quick_print(l, x, wait_for(kept), get_time())
",
    ),
    // Many ways lead to the same list.
    (
        "hay",
        "
bottom = [0]
x = bottom
for i in range(40):
	x = [x, x]
def write():
	bottom[0] = 1
	return len(x)
def read():
	return len(x)
for task in [write, read, read, write]:
	quick_print(wait_for(spawn_drone(task)))
",
    ),
    // A long way down.
    (
        "hay",
        "
t = ([], 0)
for i in range(10000):
	t = (t, i)
	q = []
	q.append(t)
quick_print(get_time())
",
    ),
    // The iteration before the wait asks again when the wait begins.
    (
        "hay",
        "
def t():
	return get_time()
def helper(d):
	for i in range(d):
		pass
	till()
	for i in range(200):
		pass
def f(k, d):
	end = get_time() + 0.1
	while get_time() < end:
		pass
	ground = get_ground_type()
	h = spawn_drone(helper, d)
	i = 0
	start = get_tick_count()
	while get_ground_type() == ground:
		if i < k:
			i += 1
			x = t()
		else:
			pass
	ticks = get_tick_count() - start
	wait_for(h)
	return ticks
for k in range(3, 12):
	for d in range(50):
		quick_print(k, d, f(k, d))
",
    ),
    // Drones that each spawn their successor and end, and new functions.
    (
        "hay",
        "
def relay(n):
	if n > 0:
		spawn_drone(relay, n - 1)
relay(3000)
for i in range(1000):
	def task():
		return i
	x = wait_for(spawn_drone(task))
quick_print(x, get_time())
",
    ),
    // Long ways to a list that changes, and to lists in tuples.
    (
        "hay",
        "
first = [0]
chain = first
pairs = (first, None)
plain = None
for i in range(400):
	chain = [i, chain]
	pairs = (i, pairs)
	plain = (i, plain)
def walk(n):
	x = chain
	y = pairs
	for i in range(400):
		x = x[1]
		y = y[1]
	x.append(n)
	y[0].append(-n)
	return [str(x), str(y), x == first, plain[1][0]]
for i in range(60):
	first[0] += 1
	quick_print(wait_for(spawn_drone(walk, i)))
	if i % 3 == 0:
		chain[0] = [i]
",
    ),
    // Results that go on to other drones, whole and in parts, and change on
    // all sides.
    (
        "hay",
        "
got = []
handles = []
def make(k):
	return [k, [k, k + 1], len(got)]
def use(k, part, whole):
	part.append(k)
	got[k // 2][1].append(-k)
	again = wait_for(handles[k // 3])
	again[1].append(whole[1] == part)
	return [again, part, whole, got[k // 2], got[0][1]]
for k in range(60):
	handles.append(spawn_drone(make, k))
	got.append(wait_for(handles[k]))
	one = got[k // 2]
	x = wait_for(spawn_drone(use, k, one[1], one))
	y = wait_for(spawn_drone(use, k, x[1], x[0]))
	if k % 4 == 1:
		one[1].append('own')
	if k % 5 == 1:
		x[1].append('new')
		got[k // 3] = x[k % 4]
	quick_print(k, str(x), str(y), str(one))
",
    ),
    // Watchers, and others whose many short requests change nothing.
    (
        "maze",
        "
def watch(k):
	n = 0
	while get_time() < end:
		n += 1
		if num_items(Items.Gold) < 0 or get_water() > 2 or get_pos_y() > 90:
			quick_print(k)
		if get_entity_type(North) == Entities.Tree or get_entity_type(East) == Entities.Tree:
			quick_print(k)
		if get_ground_type() == Grounds.Soil or get_pos_x() > 90:
			quick_print(k)
		if get_entity_type() == Entities.Tree or get_world_size() < k:
			return n
	return n
plant(Entities.Bush)
use_item(Items.Weird_Substance, get_world_size() * 32)
end = get_time() + 3
handles = []
for k in range(12):
	handles.append(spawn_drone(watch, k))
moved = 0
while get_time() < end:
	for way in [North, East, South, West]:
		if move(way):
			moved += 1
for handle in handles:
	quick_print(moved, wait_for(handle), get_time())
",
    ),
    // A sliding window of keys, in a dictionary that was larger once.
    (
        "hay",
        "
d = {}
s = set()
for i in range(3000):
	d[i] = i
	s.add((i, 1))
for i in range(6000):
	d[3000 + i] = i
	s.add((3000 + i, 1))
	if i < 2990:
		d.pop(i)
		s.remove((i, 1))
	d.pop(2990 + i)
	s.remove((2990 + i, 1))
quick_print(d, s, len(d), len(s))
",
    ),
];
#[test]
#[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
fn mistakes_are_not_made_again() {
    let catalogue = catalogue();
    for (index, (board, script)) in MISTAKES.iter().enumerate() {
        let request = request(&[("main", script)], board, 90_000_000_000);
        let prepared = prepare(&catalogue, &request);
        assert_eq!(compare(&prepared, 1), Ok(Some(true)), "script {index}");
        // Later seeds of a batch use the code of the first.
        let mut cache = CodeCache::default();
        for seed in 1..4 {
            let run = prepared.inspect_seed(Engine::Fast, seed, &mut cache);
            assert!(run.is_ok_and(|run| run.is_some()), "script {index}");
        }
    }
}

/// The reference counts brackets when it looks for expressions that are too
/// deep.
#[test]
#[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
fn many_brackets_agree() {
    let test = || {
        let catalogue = catalogue();
        for count in [100, 1000, 1100] {
            let script = format!("x = {}1{}\n", "(".repeat(count), ")".repeat(count));
            let request = request(&[("main", &script)], "hay", 90_000_000_000);
            let prepared = prepare(&catalogue, &request);
            assert!(compare(&prepared, 1).is_ok(), "{count}");
        }
    };
    let large = std::thread::Builder::new().stack_size(256 << 20);
    large.spawn(test).unwrap().join().unwrap();
}

#[test]
#[ignore = "requires local game assets via TFWR_LIVE_ASSETS"]
fn random_scripts_agree() {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |text| text.parse().unwrap())
    };
    let catalogue = catalogue();
    let count = number("TFWR_ENGINE_SCRIPTS", 3000);
    let first = number("TFWR_ENGINE_FIRST", 1);
    let (next, agreed, given_up) = (AtomicU64::new(first), AtomicU64::new(0), AtomicU64::new(0));
    let failures = std::sync::Mutex::new(vec![]);
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(4, |count| count.get()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= first + count {
                        break;
                    }
                    let board = BOARDS[index as usize % BOARDS.len()];
                    let script = Script::generate(index, board);
                    if count == 1 {
                        println!("{script}");
                    }
                    let round = index as usize / BOARDS.len() % 3;
                    let limit = [7_000_000_000, 90_000_000_000, 90_000_000_000][round];
                    let mut request = request(&[("main", &script)], board, limit);
                    if board.is_empty() {
                        let mut random = Script::new(index, board);
                        let (items, unlocks) = start(&catalogue, &mut random);
                        request["items"] = items;
                        request["unlocks"] = unlocks;
                    }
                    let mut prepared = prepare(&catalogue, &request);
                    // Runs without a limit defer timers and keep mazes whole.
                    if round == 1 && finishes(&prepared, index as i32) {
                        request.as_object_mut().unwrap().remove("max_simulated_ns");
                        prepared = prepare(&catalogue, &request);
                    }
                    match compare(&prepared, index as i32) {
                        Ok(Some(true)) => agreed.fetch_add(1, Ordering::Relaxed),
                        Ok(Some(false)) => {
                            println!("the fast engine gave up on script {index}");
                            given_up.fetch_add(1, Ordering::Relaxed)
                        }
                        Ok(None) => 0,
                        Err(difference) => {
                            failures.lock().unwrap().push((index, difference));
                            0
                        }
                    };
                }
            });
        }
    });
    let mut failures = failures.into_inner().unwrap();
    failures.sort();
    println!(
        "{count} scripts: {} agreed, {} given up on, {} differ",
        agreed.load(Ordering::Relaxed),
        given_up.load(Ordering::Relaxed),
        failures.len()
    );
    if let Some((index, difference)) = failures.first() {
        for (index, difference) in failures.iter().take(12) {
            println!("script {index}: {difference}");
        }
        let board = BOARDS[*index as usize % BOARDS.len()];
        let script = Script::generate(*index, board);
        panic!("script {index} on {board}: {difference}\n{script}");
    }
    assert!(
        agreed.load(Ordering::Relaxed) * 2 > count,
        "too few scripts ran"
    );
}
