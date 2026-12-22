//! Ahead-of-time native Rust compiler for pure-compute TFWR scripts.
//!
//! When enabled (`--aot` or `TFWR_AOT=1`), eligible scripts (no world actions,
//! no spawns, no imports, no closures) are translated straight from the AST
//! into standalone Rust with unboxed numeric locals, flat open-addressed
//! hash tables, native recursion, and statically folded operation counts.
//! The compiled binary is cached on disk by the SHA-256 of its generated
//! source so repeated runs skip compilation. Any runtime edge case falls back
//! cleanly to the interpreter.
use crate::ast::{Form, Id, Literal, Program, Word};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::PathBuf,
    process::Command,
};

/// Result of running a pure-compute AOT binary.
#[derive(Clone)]
pub struct AotResult {
    pub ops: f64,
    pub output: Vec<String>,
}

/// A compiled native executable ready to run a pure-compute script.
pub struct CompiledPure {
    exe: PathBuf,
}

impl CompiledPure {
    pub fn run(&self) -> Option<AotResult> {
        let out = Command::new(&self.exe).output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = std::str::from_utf8(&out.stdout).ok()?;
        let mut lines = text.lines();
        let header = lines.next()?;
        let hex = header.strip_prefix("OK ")?;
        let bits = u64::from_str_radix(hex, 16).ok()?;
        let ops = f64::from_bits(bits);
        let mut output = Vec::new();
        for line in lines {
            let s: String = serde_json::from_str(line).ok()?;
            output.push(s);
        }
        Some(AotResult { ops, output })
    }
}

/// Global flag enabled by `--aot` or `TFWR_AOT=1`.
static AOT_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn enable() {
    AOT_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Returns `true` when AOT compilation is requested via `--aot` or `TFWR_AOT=1`.
pub fn env_enabled() -> bool {
    AOT_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
        || std::env::var("TFWR_AOT").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

const PURE_BUILTINS: &[&str] = &[
    "range",
    "len",
    "abs",
    "min",
    "max",
    "list",
    "set",
    "dict",
    "quick_print",
    "print",
];

const PURE_METHODS: &[&str] = &["append", "add"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ty {
    Num,
    Bool,
    Val,
}

struct Emitter<'a> {
    program: &'a Program,
    globals: BTreeSet<String>,
    funcs: BTreeMap<String, Id>,
    global_decls: BTreeMap<String, Ty>,
    fn_sigs: BTreeMap<String, Vec<Ty>>,
    fn_rets: BTreeMap<String, Ty>,
    locals: BTreeMap<String, Ty>,
    current_game_rules: bool,
    tmp_id: usize,
    pending_ops: i64,
    out: String,
    failed: bool,
    loop_depth: usize,
}

/// Compile a pure-compute TFWR `Program` to a cached native executable.
/// Returns `None` if the script uses features outside the pure AOT subset
/// or if `rustc` is unavailable.
pub fn compile_pure(program: &Program, current_game_rules: bool) -> Option<CompiledPure> {
    let source = emit_program(program, current_game_rules)?;
    let hash: String = Sha256::digest(source.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let dir = std::env::temp_dir().join("tfwr-sim-aot");
    let _ = fs::create_dir_all(&dir);
    let mut exe = dir.join(format!("tfwr_aot_{}", &hash[..24]));
    if cfg!(windows) {
        exe.set_extension("exe");
    }
    if exe.exists() {
        return Some(CompiledPure { exe });
    }
    let pid = std::process::id();
    let rs = dir.join(format!("tfwr_aot_{}_{pid}.rs", &hash[..24]));
    let mut tmp_exe = dir.join(format!("tfwr_aot_{}_{pid}", &hash[..24]));
    if cfg!(windows) {
        tmp_exe.set_extension("exe");
    }
    fs::write(&rs, &source).ok()?;
    let status = Command::new("rustc")
        .args([
            "-C",
            "opt-level=3",
            "-C",
            "target-cpu=native",
            "-C",
            "codegen-units=1",
            "-A",
            "warnings",
        ])
        .arg(&rs)
        .arg("-o")
        .arg(&tmp_exe)
        .status()
        .ok()?;
    let _ = fs::remove_file(&rs);
    let _ = fs::remove_file(tmp_exe.with_extension("pdb"));
    if !status.success() {
        let _ = fs::remove_file(&tmp_exe);
        return None;
    }
    let _ = fs::rename(&tmp_exe, &exe);
    if !exe.exists() {
        return None;
    }
    Some(CompiledPure { exe })
}

const RUNTIME_PRELUDE: &str = r#"
use std::io::Write;

#[derive(Clone, Copy)]
enum Val {
    None,
    Bool(bool),
    Num(f64),
    List(usize),
    Dict(usize),
    Set(usize),
    Tup2(f64, f64),
    Tuple(usize),
}

impl Val {
    #[inline(always)]
    fn num(self) -> f64 {
        match self {
            Val::Num(n) => n,
            _ => fallback(),
        }
    }
    #[inline(always)]
    fn truth(self) -> bool {
        match self {
            Val::Bool(b) => b,
            Val::Num(n) => n != 0.0,
            Val::None => false,
            _ => fallback(),
        }
    }
}

#[inline(never)]
#[cold]
fn fallback() -> ! {
    println!("FALLBACK");
    std::process::exit(0);
}

#[inline(always)]
fn tfwr_floor_div(a: f64, b: f64) -> f64 {
    if b == 0.0 { fallback(); }
    (a / b).floor()
}

#[inline(always)]
fn tfwr_mod(a: f64, b: f64) -> f64 {
    if b == 0.0 { fallback(); }
    let r = a % b;
    if r * b < 0.0 { r + b } else { r }
}

#[inline(always)]
fn num_hash(n: f64) -> u64 {
    let bits = if n == 0.0 { 0u64 } else if n.is_nan() { 0x7ff0_0000_0000_0000 } else { n.to_bits() };
    let h = ((bits as u32) ^ ((bits >> 32) as u32)) as i32 & i32::MAX;
    let mut x = h as u64;
    x = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    x ^ (x >> 32)
}

#[inline(always)]
fn num_key(n: f64) -> u64 {
    if n == 0.0 { 0 } else { n.to_bits() }
}

/// Fast open-addressed dictionary keyed by TFWR numbers, preserving insertion order.
struct NumDict {
    keys: Vec<f64>,
    vals: Vec<Val>,
    key_bits: Vec<u64>,
    buckets: Vec<u32>, // 0 = empty, else index + 1
}
impl NumDict {
    fn new() -> Self {
        Self { keys: vec![], vals: vec![], key_bits: vec![], buckets: vec![] }
    }
    fn grow(&mut self) {
        let cap = (self.buckets.len() * 2).max(16);
        self.buckets.clear();
        self.buckets.resize(cap, 0);
        let mask = cap - 1;
        for (i, &k) in self.keys.iter().enumerate() {
            let mut slot = (num_hash(k) as usize) & mask;
            while self.buckets[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            self.buckets[slot] = (i + 1) as u32;
        }
    }
    #[inline(always)]
    fn get(&self, k: f64) -> Option<Val> {
        if self.buckets.is_empty() { return None; }
        let mask = self.buckets.len() - 1;
        let kb = num_key(k);
        let mut slot = (num_hash(k) as usize) & mask;
        loop {
            let e = self.buckets[slot];
            if e == 0 { return None; }
            let idx = (e - 1) as usize;
            if self.key_bits[idx] == kb { return Some(self.vals[idx]); }
            slot = (slot + 1) & mask;
        }
    }
    #[inline(always)]
    fn get_num(&self, k: f64) -> f64 {
        match self.get(k) { Some(Val::Num(n)) => n, _ => fallback() }
    }
    #[inline(always)]
    fn contains(&self, k: f64) -> bool {
        self.get(k).is_some()
    }
    #[inline(always)]
    fn set(&mut self, k: f64, v: Val) {
        if (self.keys.len() + 1) * 2 > self.buckets.len() {
            self.grow();
        }
        let mask = self.buckets.len() - 1;
        let kb = num_key(k);
        let mut slot = (num_hash(k) as usize) & mask;
        loop {
            let e = self.buckets[slot];
            if e == 0 {
                let idx = self.keys.len();
                self.keys.push(k);
                self.key_bits.push(kb);
                self.vals.push(v);
                self.buckets[slot] = (idx + 1) as u32;
                return;
            }
            let idx = (e - 1) as usize;
            if self.key_bits[idx] == kb {
                self.vals[idx] = v;
                return;
            }
            slot = (slot + 1) & mask;
        }
    }
    #[inline(always)]
    fn add_num(&mut self, k: f64, delta: f64) {
        if self.buckets.is_empty() { fallback(); }
        let mask = self.buckets.len() - 1;
        let kb = num_key(k);
        let mut slot = (num_hash(k) as usize) & mask;
        loop {
            let e = self.buckets[slot];
            if e == 0 { fallback(); }
            let idx = (e - 1) as usize;
            if self.key_bits[idx] == kb {
                let cur = self.vals[idx].num();
                self.vals[idx] = Val::Num(cur + delta);
                return;
            }
            slot = (slot + 1) & mask;
        }
    }
}

struct NumSet {
    keys: Vec<f64>,
    key_bits: Vec<u64>,
    buckets: Vec<u32>,
}
impl NumSet {
    fn new() -> Self {
        Self { keys: vec![], key_bits: vec![], buckets: vec![] }
    }
    fn grow(&mut self) {
        let cap = (self.buckets.len() * 2).max(16);
        self.buckets.clear();
        self.buckets.resize(cap, 0);
        let mask = cap - 1;
        for (i, &k) in self.keys.iter().enumerate() {
            let mut slot = (num_hash(k) as usize) & mask;
            while self.buckets[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            self.buckets[slot] = (i + 1) as u32;
        }
    }
    #[inline(always)]
    fn contains(&self, k: f64) -> bool {
        if self.buckets.is_empty() { return false; }
        let mask = self.buckets.len() - 1;
        let kb = num_key(k);
        let mut slot = (num_hash(k) as usize) & mask;
        loop {
            let e = self.buckets[slot];
            if e == 0 { return false; }
            let idx = (e - 1) as usize;
            if self.key_bits[idx] == kb { return true; }
            slot = (slot + 1) & mask;
        }
    }
    #[inline(always)]
    fn insert(&mut self, k: f64) {
        if (self.keys.len() + 1) * 2 > self.buckets.len() {
            self.grow();
        }
        let mask = self.buckets.len() - 1;
        let kb = num_key(k);
        let mut slot = (num_hash(k) as usize) & mask;
        loop {
            let e = self.buckets[slot];
            if e == 0 {
                let idx = self.keys.len();
                self.keys.push(k);
                self.key_bits.push(kb);
                self.buckets[slot] = (idx + 1) as u32;
                return;
            }
            let idx = (e - 1) as usize;
            if self.key_bits[idx] == kb {
                return;
            }
            slot = (slot + 1) & mask;
        }
    }
}

struct Rt {
    ops: f64,
    lists: Vec<Vec<Val>>,
    dicts: Vec<NumDict>,
    sets: Vec<NumSet>,
    tuples: Vec<Vec<Val>>,
    output: Vec<String>,
}
impl Rt {
    fn new() -> Self {
        Self { ops: 0.0, lists: vec![], dicts: vec![], sets: vec![], tuples: vec![], output: vec![] }
    }
    #[inline(always)]
    fn new_list(&mut self, v: Vec<Val>) -> Val {
        let id = self.lists.len();
        self.lists.push(v);
        Val::List(id)
    }
    #[inline(always)]
    fn new_dict(&mut self) -> Val {
        let id = self.dicts.len();
        self.dicts.push(NumDict::new());
        Val::Dict(id)
    }
    #[inline(always)]
    fn new_set(&mut self) -> Val {
        let id = self.sets.len();
        self.sets.push(NumSet::new());
        Val::Set(id)
    }
    #[inline(always)]
    fn list_get(&self, l: Val, i: f64) -> Val {
        let Val::List(id) = l else { fallback() };
        let v = &self.lists[id];
        let mut idx = i as isize;
        if idx < 0 { idx += v.len() as isize; }
        if idx < 0 || idx as usize >= v.len() { fallback(); }
        v[idx as usize]
    }
    #[inline(always)]
    fn get_index(&self, c: Val, k: f64) -> Val {
        match c {
            Val::List(id) => self.list_get(c, k),
            Val::Dict(id) => match self.dicts[id].get(k) { Some(v) => v, None => fallback() },
            _ => fallback(),
        }
    }
    #[inline(always)]
    fn set_index(&mut self, c: Val, k: f64, v: Val) {
        match c {
            Val::Dict(id) => self.dicts[id].set(k, v),
            Val::List(id) => {
                let list = &mut self.lists[id];
                let mut idx = k as isize;
                if idx < 0 { idx += list.len() as isize; }
                if idx < 0 || idx as usize >= list.len() { fallback(); }
                list[idx as usize] = v;
            }
            _ => fallback(),
        }
    }
    #[inline(always)]
    fn add_index_num(&mut self, c: Val, k: f64, delta: f64) {
        match c {
            Val::Dict(id) => self.dicts[id].add_num(k, delta),
            Val::List(id) => {
                let list = &mut self.lists[id];
                let mut idx = k as isize;
                if idx < 0 { idx += list.len() as isize; }
                if idx < 0 || idx as usize >= list.len() { fallback(); }
                let cur = list[idx as usize].num();
                list[idx as usize] = Val::Num(cur + delta);
            }
            _ => fallback(),
        }
    }
    #[inline(always)]
    fn len_of(&self, c: Val) -> f64 {
        match c {
            Val::List(id) => self.lists[id].len() as f64,
            Val::Dict(id) => self.dicts[id].keys.len() as f64,
            Val::Set(id) => self.sets[id].keys.len() as f64,
            Val::Tup2(_, _) => 2.0,
            Val::Tuple(id) => self.tuples[id].len() as f64,
            _ => fallback(),
        }
    }
    #[inline(always)]
    fn contains_num(&self, c: Val, k: f64) -> bool {
        match c {
            Val::Set(id) => self.sets[id].contains(k),
            Val::Dict(id) => self.dicts[id].contains(k),
            Val::List(id) => self.lists[id].iter().any(|x| matches!(x, Val::Num(n) if *n == k)),
            _ => fallback(),
        }
    }
    #[inline(always)]
    fn list_append(&mut self, l: Val, v: Val) {
        let Val::List(id) = l else { fallback() };
        self.lists[id].push(v);
    }
    #[inline(always)]
    fn set_add(&mut self, s: Val, v: f64) {
        let Val::Set(id) = s else { fallback() };
        self.sets[id].insert(v);
    }
    fn fmt_val(&self, v: Val) -> String {
        match v {
            Val::None => "None".into(),
            Val::Bool(true) => "True".into(),
            Val::Bool(false) => "False".into(),
            Val::Num(n) => {
                if n == 0.0 {
                    "0".into()
                } else if n.fract() == 0.0 && n.abs() < 1e15 {
                    format!("{}", n as i64)
                } else {
                    format!("{n}")
                }
            }
            _ => fallback(),
        }
    }
    fn print(&mut self, vals: &[Val]) {
        let s: Vec<String> = vals.iter().map(|&v| self.fmt_val(v)).collect();
        self.output.push(s.join(" "));
    }
    fn finish(&self) {
        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
        let _ = writeln!(out, "OK {:016x}", self.ops.to_bits());
        for line in &self.output {
            let mut esc = String::with_capacity(line.len() + 2);
            esc.push('"');
            for ch in line.chars() {
                match ch {
                    '"' => esc.push_str("\\\""),
                    '\\' => esc.push_str("\\\\"),
                    '\n' => esc.push_str("\\n"),
                    '\r' => esc.push_str("\\r"),
                    '\t' => esc.push_str("\\t"),
                    c if (c as u32) < 0x20 => { let _ = write_hex(&mut esc, c as u32); }
                    c => esc.push(c),
                }
            }
            esc.push('"');
            let _ = writeln!(out, "{esc}");
        }
    }
}
fn write_hex(s: &mut String, c: u32) -> std::fmt::Result {
    use std::fmt::Write;
    write!(s, "\\u{:04x}", c)
}
"#;

fn emit_program(program: &Program, current_game_rules: bool) -> Option<String> {
    if !program.wildcard_modules.is_empty() {
        return None;
    }
    // Check root statements and collect top-level definitions and globals.
    let root = &program.nodes[program.root];
    if !matches!(root.form, Form::Sequence) {
        return None;
    }
    let mut emitter = Emitter {
        program,
        globals: BTreeSet::new(),
        funcs: BTreeMap::new(),
        global_decls: BTreeMap::new(),
        fn_sigs: BTreeMap::new(),
        fn_rets: BTreeMap::new(),
        locals: BTreeMap::new(),
        current_game_rules,
        tmp_id: 0,
        pending_ops: 0,
        out: String::new(),
        failed: false,
        loop_depth: 0,
    };

    // Quick eligibility check across the entire AST.
    for node in &program.nodes {
        match &node.form {
            Form::Import(import)
                if program.imports[*import as usize].modules != ["__builtins__"] =>
            {
                return None;
            }
            Form::Global | Form::Set => return None,
            Form::Literal(
                Literal::Text(_)
                | Literal::Direction(_)
                | Literal::Bag(_)
                | Literal::Resource { .. },
            ) => {
                return None;
            }
            _ => {}
        }
    }

    // Collect top-level defs and globals (including names assigned inside
    // top-level loops/branches).
    let mut init_stmts = Vec::new();
    for &child_id in program.children(root) {
        let child = &program.nodes[child_id];
        match &child.form {
            Form::Definition { name, .. } => {
                let fn_node = program.children(child)[0];
                if !matches!(program.nodes[fn_node].form, Form::Function(_)) {
                    return None;
                }
                let name = &program.words[*name];
                emitter.funcs.insert(name.to_owned(), fn_node);
                emitter.globals.insert(name.to_owned());
                init_stmts.push(child_id);
            }
            _ => {
                collect_top_level_names(
                    program,
                    child_id,
                    &mut emitter.globals,
                    &mut emitter.global_decls,
                );
                init_stmts.push(child_id);
            }
        }
    }

    // Infer numeric parameters/returns conservatively (all params as f64 if
    // only numeric calls; otherwise Val). For simplicity & safety, check if
    // every call site passes numeric expressions and body uses numeric ops.
    let func_names: Vec<String> = emitter.funcs.keys().cloned().collect();
    for name in &func_names {
        let fn_id = emitter.funcs[name];
        let Form::Function(function) = program.nodes[fn_id].form else {
            return None;
        };
        let parameters = &program.functions[function as usize].parameters;
        emitter
            .fn_sigs
            .insert(name.clone(), vec![Ty::Num; parameters.len()]);
        emitter.fn_rets.insert(name.clone(), Ty::Num);
    }

    // Emit runtime prelude.
    emitter.out.push_str(RUNTIME_PRELUDE);

    // Globals struct fields.
    emitter.out.push_str("\nstruct Globals {\n");
    for name in emitter.global_decls.keys() {
        let _ = writeln!(emitter.out, "    g_{name}: Val,");
    }
    emitter
        .out
        .push_str("}\nimpl Globals {\n    fn new() -> Self { Self { ");
    for name in emitter.global_decls.keys() {
        let _ = write!(emitter.out, "g_{name}: Val::None, ");
    }
    emitter.out.push_str("} }\n}\n\n");

    // Emit each function.
    for name in &func_names {
        let fn_id = emitter.funcs[name];
        if !emitter.emit_function(name, fn_id) {
            return None;
        }
    }

    // Emit main.
    emitter.locals.clear();
    emitter.pending_ops = 0;
    emitter.out.push_str("fn main() {\n    let mut rt_owned = Rt::new();\n    let mut g_owned = Globals::new();\n    let rt = &mut rt_owned;\n    let g = &mut g_owned;\n");
    // Pre-declare any top-level loop locals that aren't in global_decls.
    let mut main_stmts = String::new();
    let saved_out = std::mem::take(&mut emitter.out);
    for stmt in init_stmts {
        if !emitter.emit_stmt(stmt, "    ", false) {
            return None;
        }
    }
    emitter.flush_ops("    ");
    main_stmts.push_str(&emitter.out);
    emitter.out = saved_out;
    emitter.out.push_str(&main_stmts);
    emitter.out.push_str("    rt.finish();\n}\n");

    if emitter.failed {
        return None;
    }
    Some(emitter.out)
}

fn collect_top_level_names(
    program: &Program,
    id: Id,
    globals: &mut BTreeSet<String>,
    global_decls: &mut BTreeMap<String, Ty>,
) {
    let node = &program.nodes[id];
    match &node.form {
        Form::Definition { .. } | Form::Function(_) => {}
        Form::Assignment(_) => {
            if let Form::Name(name) = program.nodes[program.children(node)[0]].form {
                let name = &program.words[name];
                globals.insert(name.to_owned());
                global_decls.entry(name.to_owned()).or_insert(Ty::Val);
            }
        }
        Form::For { pattern } => {
            if let Form::Name(name) = program.nodes[*pattern].form {
                let name = &program.words[name];
                globals.insert(name.to_owned());
                global_decls.entry(name.to_owned()).or_insert(Ty::Val);
            }
            for &c in program.children(node) {
                collect_top_level_names(program, c, globals, global_decls);
            }
        }
        _ => {
            for &c in program.children(node) {
                collect_top_level_names(program, c, globals, global_decls);
            }
        }
    }
}

impl Emitter<'_> {
    fn fresh(&mut self, prefix: &str) -> String {
        let id = self.tmp_id;
        self.tmp_id += 1;
        format!("{prefix}_{id}")
    }

    fn flush_ops(&mut self, indent: &str) {
        if self.pending_ops != 0 {
            let _ = writeln!(self.out, "{indent}rt.ops += {}.0;", self.pending_ops);
            self.pending_ops = 0;
        }
    }

    fn add_ops(&mut self, ops: i64) {
        self.pending_ops += ops;
    }

    fn emit_function(&mut self, name: &str, fn_id: Id) -> bool {
        let Form::Function(function) = self.program.nodes[fn_id].form else {
            return false;
        };
        let function = &self.program.functions[function as usize];
        let texts = |names: &[Word]| -> Vec<String> {
            let texts = names.iter().map(|name| self.program.words[*name].into());
            texts.collect()
        };
        let parameters = &texts(&function.parameters);
        let locals = &texts(&function.locals);
        let body = self.program.children(&self.program.nodes[fn_id])[0];
        let body_node = &self.program.nodes[body];
        if !matches!(body_node.form, Form::Sequence) {
            return false;
        }

        self.locals.clear();
        self.pending_ops = 0;
        self.loop_depth = 0;
        for p in parameters {
            self.locals.insert(p.clone(), Ty::Num);
        }
        for l in locals {
            if !self.locals.contains_key(l) {
                self.locals.insert(l.clone(), Ty::Val);
            }
        }

        // Write signature.
        let _ = write!(self.out, "fn fn_{name}(rt: &mut Rt, g: &mut Globals");
        for p in parameters {
            let _ = write!(self.out, ", mut l_{p}: f64");
        }
        let _ = writeln!(self.out, ") -> f64 {{");
        // Initialize non-parameter locals.
        for l in locals {
            if !parameters.contains(l) {
                let _ = writeln!(self.out, "    let mut l_{l}: Val = Val::None;");
            }
        }
        for &stmt in self.program.children(body_node) {
            if !self.emit_stmt(stmt, "    ", true) {
                return false;
            }
        }
        self.flush_ops("    ");
        let _ = writeln!(self.out, "    0.0\n}}\n");
        true
    }

    fn emit_stmt(&mut self, id: Id, indent: &str, in_fn: bool) -> bool {
        let node = &self.program.nodes[id];
        match &node.form {
            Form::Import(import) => {
                self.program.imports[*import as usize].modules == ["__builtins__"]
            }
            Form::Pass => {
                self.add_ops(1);
                true
            }
            Form::Break => {
                if self.loop_depth == 0 {
                    return false;
                }
                self.flush_ops(indent);
                let _ = writeln!(self.out, "{indent}break;");
                true
            }
            Form::Continue => {
                if self.loop_depth == 0 {
                    return false;
                }
                self.flush_ops(indent);
                let _ = writeln!(self.out, "{indent}continue;");
                true
            }
            Form::Definition { .. } => {
                // Top-level def: charge 1 op for Op::Define.
                if in_fn {
                    return false;
                }
                self.add_ops(1);
                true
            }
            Form::Return => {
                if !in_fn {
                    return false;
                }
                let val = if let Some(&expr) = self.program.children(node).first() {
                    let Some((e, t)) = self.emit_expr(expr, indent) else {
                        return false;
                    };
                    match t {
                        Ty::Num => e,
                        Ty::Val => format!("({e}).num()"),
                        Ty::Bool => return false,
                    }
                } else {
                    "0.0".into()
                };
                self.flush_ops(indent);
                let _ = writeln!(self.out, "{indent}return {val};");
                true
            }
            Form::Assignment(op) => {
                let lhs = self.program.children(node)[0];
                let rhs = self.program.children(node)[1];
                let lhs_node = &self.program.nodes[lhs];
                match &lhs_node.form {
                    Form::Name(name) => {
                        let name = &self.program.words[*name];
                        let Some((re, rt)) = self.emit_expr(rhs, indent) else {
                            return false;
                        };
                        let is_global =
                            !self.locals.contains_key(name) && self.global_decls.contains_key(name);
                        let is_local_num = self.locals.get(name) == Some(&Ty::Num);
                        if op == "=" {
                            if is_global {
                                let v = Self::box_val(&re, rt);
                                let _ = writeln!(self.out, "{indent}g.g_{name} = {v};");
                            } else if is_local_num {
                                let n = Self::unbox_num(&re, rt);
                                let _ = writeln!(self.out, "{indent}l_{name} = {n};");
                            } else {
                                if !self.locals.contains_key(name) {
                                    // Top-level variable not in global_decls.
                                    return false;
                                }
                                let v = Self::box_val(&re, rt);
                                let _ = writeln!(self.out, "{indent}l_{name} = {v};");
                            }
                        } else {
                            let bin = match &**op {
                                "+=" => "+",
                                "-=" => "-",
                                "*=" => "*",
                                "/=" => "/",
                                "//=" => "//",
                                "%=" => "%",
                                _ => return false,
                            };
                            let rhs_n = Self::unbox_num(&re, rt);
                            self.add_ops(1);
                            if is_global {
                                let tmp = self.fresh("rhs");
                                let _ = writeln!(self.out, "{indent}let {tmp} = {rhs_n};");
                                let expr = Self::num_bin(bin, &format!("g.g_{name}.num()"), &tmp);
                                let _ =
                                    writeln!(self.out, "{indent}g.g_{name} = Val::Num({expr});");
                            } else if is_local_num {
                                let tmp = self.fresh("rhs");
                                let _ = writeln!(self.out, "{indent}let {tmp} = {rhs_n};");
                                let expr = Self::num_bin(bin, &format!("l_{name}"), &tmp);
                                let _ = writeln!(self.out, "{indent}l_{name} = {expr};");
                            } else {
                                let tmp = self.fresh("rhs");
                                let _ = writeln!(self.out, "{indent}let {tmp} = {rhs_n};");
                                let expr = Self::num_bin(bin, &format!("l_{name}.num()"), &tmp);
                                let _ = writeln!(self.out, "{indent}l_{name} = Val::Num({expr});");
                            }
                        }
                        true
                    }
                    Form::Binary { op: bop, .. } if bop == "[]" => {
                        let container_id = self.program.children(lhs_node)[0];
                        let idx_id = self.program.children(lhs_node)[1];
                        let idx_node = &self.program.nodes[idx_id];
                        let key_id = if matches!(idx_node.form, Form::Sequence | Form::Bracket)
                            && self.program.children(idx_node).len() == 1
                        {
                            self.program.children(idx_node)[0]
                        } else {
                            return false;
                        };
                        let Some((ce, ct)) = self.emit_expr(container_id, indent) else {
                            return false;
                        };
                        if ct != Ty::Val {
                            return false;
                        }
                        let Some((ke, kt)) = self.emit_expr(key_id, indent) else {
                            return false;
                        };
                        let kn = Self::unbox_num(&ke, kt);
                        let Some((re, rt)) = self.emit_expr(rhs, indent) else {
                            return false;
                        };
                        if op == "=" {
                            self.add_ops(1);
                            let rv = Self::box_val(&re, rt);
                            let _ = writeln!(self.out, "{indent}rt.set_index({ce}, {kn}, {rv});");
                            true
                        } else if op == "+=" {
                            self.add_ops(2);
                            let rn = Self::unbox_num(&re, rt);
                            let _ =
                                writeln!(self.out, "{indent}rt.add_index_num({ce}, {kn}, {rn});");
                            true
                        } else {
                            false
                        }
                    }
                    _ => false,
                }
            }
            Form::If => {
                // Children: [cond, then_seq, (cond2, then2, ...), optional else_seq]
                let mut i = 0;
                let mut first = true;
                while i + 1 < self.program.children(node).len() {
                    let cond = self.program.children(node)[i];
                    let body = self.program.children(node)[i + 1];
                    let Some((ce, ct)) = self.emit_expr(cond, indent) else {
                        return false;
                    };
                    let cb = Self::unbox_bool(&ce, ct);
                    self.add_ops(1); // Op::Test charge
                    self.flush_ops(indent);
                    let kw = if first { "if" } else { "} else if" };
                    let _ = writeln!(self.out, "{indent}{kw} {cb} {{");
                    first = false;
                    if !self.emit_seq(body, &format!("{indent}    "), in_fn) {
                        return false;
                    }
                    self.flush_ops(&format!("{indent}    "));
                    i += 2;
                }
                if i < self.program.children(node).len() {
                    let else_body = self.program.children(node)[i];
                    let _ = writeln!(self.out, "{indent}}} else {{");
                    if !self.emit_seq(else_body, &format!("{indent}    "), in_fn) {
                        return false;
                    }
                    self.flush_ops(&format!("{indent}    "));
                }
                let _ = writeln!(self.out, "{indent}}}");
                true
            }
            Form::While => {
                let cond = self.program.children(node)[0];
                let body = self.program.children(node)[1];
                // Initial entry charges 1 op for Op::Test; loop repeats charge 0.
                self.add_ops(1);
                self.flush_ops(indent);
                let _ = writeln!(self.out, "{indent}loop {{");
                let inner = format!("{indent}    ");
                let Some((ce, ct)) = self.emit_expr(cond, &inner) else {
                    return false;
                };
                let cb = Self::unbox_bool(&ce, ct);
                self.flush_ops(&inner);
                let _ = writeln!(self.out, "{inner}if !({cb}) {{ break; }}");
                self.loop_depth += 1;
                if !self.emit_seq(body, &inner, in_fn) {
                    return false;
                }
                self.loop_depth -= 1;
                self.flush_ops(&inner);
                let _ = writeln!(self.out, "{indent}}}");
                true
            }
            Form::For { pattern } => {
                let iter_id = self.program.children(node)[0];
                let body = self.program.children(node)[1];
                let Form::Name(var) = self.program.nodes[*pattern].form else {
                    return false;
                };
                let var = &self.program.words[var];
                let is_global =
                    !self.locals.contains_key(var) && self.global_decls.contains_key(var);
                let is_local_num = self.locals.get(var) == Some(&Ty::Num);
                let assign_var = |out: &mut String, indent: &str, expr: &str| {
                    if is_global {
                        let _ = writeln!(out, "{indent}g.g_{var} = {expr};");
                    } else if is_local_num {
                        let _ = writeln!(out, "{indent}l_{var} = ({expr}).num();");
                    } else {
                        let _ = writeln!(out, "{indent}l_{var} = {expr};");
                    }
                };
                // Fast path for `for x in range(...)`.
                let iter_node = &self.program.nodes[iter_id];
                if matches!(iter_node.form, Form::Call)
                    && matches!(self.program.nodes[self.program.children(iter_node)[0]].form, Form::Name(n) if self.program.words[n] == *"range")
                {
                    let args = self
                        .program
                        .children(&self.program.nodes[self.program.children(iter_node)[1]]);
                    let (start, end, step) = match args {
                        [e] => {
                            let Some((ee, et)) = self.emit_expr(*e, indent) else {
                                return false;
                            };
                            (
                                "0.0".to_string(),
                                Self::unbox_num(&ee, et),
                                "1.0".to_string(),
                            )
                        }
                        [s, e] => {
                            let Some((se, st)) = self.emit_expr(*s, indent) else {
                                return false;
                            };
                            let Some((ee, et)) = self.emit_expr(*e, indent) else {
                                return false;
                            };
                            (
                                Self::unbox_num(&se, st),
                                Self::unbox_num(&ee, et),
                                "1.0".to_string(),
                            )
                        }
                        [s, e, stp] => {
                            let Some((se, st)) = self.emit_expr(*s, indent) else {
                                return false;
                            };
                            let Some((ee, et)) = self.emit_expr(*e, indent) else {
                                return false;
                            };
                            let Some((spe, spt)) = self.emit_expr(*stp, indent) else {
                                return false;
                            };
                            (
                                Self::unbox_num(&se, st),
                                Self::unbox_num(&ee, et),
                                Self::unbox_num(&spe, spt),
                            )
                        }
                        _ => return false,
                    };
                    self.add_ops(2); // range() = 1, ForSetup = 1
                    self.flush_ops(indent);
                    let cur = self.fresh("rng_cur");
                    let lim = self.fresh("rng_end");
                    let stv = self.fresh("rng_step");
                    let _ = writeln!(self.out, "{indent}let mut {cur}: f64 = {start};");
                    let _ = writeln!(self.out, "{indent}let {lim}: f64 = {end};");
                    let _ = writeln!(self.out, "{indent}let {stv}: f64 = {step};");
                    let _ = writeln!(self.out, "{indent}if {stv}.abs() < 0.01 {{ fallback(); }}");
                    let _ = writeln!(
                        self.out,
                        "{indent}while if {stv} > 0.0 {{ {cur} < {lim} }} else {{ {cur} > {lim} }} {{"
                    );
                    let inner = format!("{indent}    ");
                    assign_var(&mut self.out, &inner, &format!("Val::Num({cur})"));
                    let _ = writeln!(self.out, "{inner}{cur} += {stv};");
                    self.loop_depth += 1;
                    if !self.emit_seq(body, &inner, in_fn) {
                        return false;
                    }
                    self.loop_depth -= 1;
                    self.flush_ops(&inner);
                    let _ = writeln!(self.out, "{indent}}}");
                    return true;
                }
                // Iterate over list / dict / set.
                let Some((ie, it)) = self.emit_expr(iter_id, indent) else {
                    return false;
                };
                if it != Ty::Val {
                    return false;
                }
                self.add_ops(1); // ForSetup
                self.flush_ops(indent);
                let col = self.fresh("col");
                let idx = self.fresh("it");
                let len = self.fresh("ilen");
                let _ = writeln!(self.out, "{indent}let {col} = {ie};");
                let _ = writeln!(
                    self.out,
                    "{indent}let {len} = match {col} {{ Val::List(id) => rt.lists[id].len(), Val::Dict(id) => rt.dicts[id].keys.len(), Val::Set(id) => rt.sets[id].keys.len(), _ => fallback() }};"
                );
                let _ = writeln!(self.out, "{indent}for {idx} in 0..{len} {{");
                let inner = format!("{indent}    ");
                let item = format!(
                    "match {col} {{ Val::List(id) => rt.lists[id][{idx}], Val::Dict(id) => Val::Num(rt.dicts[id].keys[{idx}]), Val::Set(id) => Val::Num(rt.sets[id].keys[{idx}]), _ => fallback() }}"
                );
                assign_var(&mut self.out, &inner, &item);
                self.loop_depth += 1;
                if !self.emit_seq(body, &inner, in_fn) {
                    return false;
                }
                self.loop_depth -= 1;
                self.flush_ops(&inner);
                let _ = writeln!(self.out, "{indent}}}");
                true
            }
            Form::Call => {
                // Statement-position call (e.g. quick_print, values.append, seen.add).
                let Some((e, _)) = self.emit_expr(id, indent) else {
                    return false;
                };
                if !e.is_empty() && e != "Val::None" {
                    let _ = writeln!(self.out, "{indent}let _ = {e};");
                }
                true
            }
            _ => false,
        }
    }

    fn emit_seq(&mut self, id: Id, indent: &str, in_fn: bool) -> bool {
        let node = &self.program.nodes[id];
        if !matches!(node.form, Form::Sequence) {
            return self.emit_stmt(id, indent, in_fn);
        }
        for &child in self.program.children(node) {
            if !self.emit_stmt(child, indent, in_fn) {
                return false;
            }
        }
        true
    }

    fn emit_expr(&mut self, id: Id, indent: &str) -> Option<(String, Ty)> {
        let node = &self.program.nodes[id];
        match &node.form {
            Form::Literal(Literal::Number(number)) => {
                let n = number.get();
                let s = if n.is_finite() {
                    format!("{n:?}_f64")
                } else {
                    return None;
                };
                Some((s, Ty::Num))
            }
            Form::Literal(Literal::Bool(b)) => Some((format!("{b}"), Ty::Bool)),
            Form::Literal(Literal::None) => Some(("Val::None".into(), Ty::Val)),
            Form::Name(name) => {
                let name = &self.program.words[*name];
                if let Some(&ty) = self.locals.get(name) {
                    Some((format!("l_{name}"), ty))
                } else if self.global_decls.contains_key(name) {
                    Some((format!("g.g_{name}"), Ty::Val))
                } else {
                    None
                }
            }
            Form::Unary(op) => {
                let (e, t) = self.emit_expr(self.program.children(node)[0], indent)?;
                match &**op {
                    "-" => Some((format!("(-({}))", Self::unbox_num(&e, t)), Ty::Num)),
                    "+" => Some((Self::unbox_num(&e, t), Ty::Num)),
                    "not" => Some((format!("(!({}))", Self::unbox_bool(&e, t)), Ty::Bool)),
                    _ => None,
                }
            }
            Form::Binary { op, .. } => {
                if op == "[]" {
                    let (ce, ct) = self.emit_expr(self.program.children(node)[0], indent)?;
                    if ct != Ty::Val {
                        return None;
                    }
                    let idx_node = &self.program.nodes[self.program.children(node)[1]];
                    if !matches!(idx_node.form, Form::Sequence | Form::Bracket)
                        || self.program.children(idx_node).len() != 1
                    {
                        return None;
                    }
                    let (ke, kt) = self.emit_expr(self.program.children(idx_node)[0], indent)?;
                    let kn = Self::unbox_num(&ke, kt);
                    self.add_ops(1);
                    return Some((format!("rt.get_index({ce}, {kn})"), Ty::Val));
                }
                if op == "and" || op == "or" {
                    let (le, lt) = self.emit_expr(self.program.children(node)[0], indent)?;
                    let (re, rt) = self.emit_expr(self.program.children(node)[1], indent)?;
                    self.add_ops(1);
                    let lb = Self::unbox_bool(&le, lt);
                    let rb = Self::unbox_bool(&re, rt);
                    let op_s = if op == "and" { "&&" } else { "||" };
                    return Some((format!("(({lb}) {op_s} ({rb}))"), Ty::Bool));
                }
                let (le, lt) = self.emit_expr(self.program.children(node)[0], indent)?;
                let (re, rt) = self.emit_expr(self.program.children(node)[1], indent)?;
                let ln = Self::unbox_num(&le, lt);
                let rn = Self::unbox_num(&re, rt);
                self.add_ops(1);
                let expr = Self::num_bin(op, &ln, &rn);
                if expr.is_empty() {
                    return None;
                }
                Some((expr, Ty::Num))
            }
            Form::Comparison(operators) => {
                let ops = self.program.operators(*operators);
                if ops.len() != 1 {
                    return None;
                }
                let op = &*ops[0];
                let (le, lt) = self.emit_expr(self.program.children(node)[0], indent)?;
                let (re, rt) = self.emit_expr(self.program.children(node)[1], indent)?;
                self.add_ops(1);
                match op {
                    "==" | "!=" | "<" | "<=" | ">" | ">=" => {
                        let ln = Self::unbox_num(&le, lt);
                        let rn = Self::unbox_num(&re, rt);
                        Some((format!("(({ln}) {op} ({rn}))"), Ty::Bool))
                    }
                    "in" | "not in" => {
                        if rt != Ty::Val {
                            return None;
                        }
                        let ln = Self::unbox_num(&le, lt);
                        let call = format!("rt.contains_num({re}, {ln})");
                        Some((
                            if op == "not in" {
                                format!("(!{call})")
                            } else {
                                call
                            },
                            Ty::Bool,
                        ))
                    }
                    _ => None,
                }
            }
            Form::List => {
                let seq = &self.program.nodes[self.program.children(node)[0]];
                let mut elems = Vec::new();
                for &c in self.program.children(seq) {
                    let (e, t) = self.emit_expr(c, indent)?;
                    elems.push(Self::box_val(&e, t));
                }
                self.add_ops(elems.len().max(1) as i64);
                let body = elems.join(", ");
                Some((format!("rt.new_list(vec![{body}])"), Ty::Val))
            }
            Form::Tuple => {
                let seq = &self.program.nodes[self.program.children(node)[0]];
                if self.program.children(seq).len() == 2 {
                    let (a, at) = self.emit_expr(self.program.children(seq)[0], indent)?;
                    let (b, bt) = self.emit_expr(self.program.children(seq)[1], indent)?;
                    self.add_ops(1);
                    let an = Self::unbox_num(&a, at);
                    let bn = Self::unbox_num(&b, bt);
                    return Some((format!("Val::Tup2({an}, {bn})"), Ty::Val));
                }
                let mut elems = Vec::new();
                for &c in self.program.children(seq) {
                    let (e, t) = self.emit_expr(c, indent)?;
                    elems.push(Self::box_val(&e, t));
                }
                self.add_ops(1);
                let body = elems.join(", ");
                Some((
                    format!(
                        "{{ let id = rt.tuples.len(); rt.tuples.push(vec![{body}]); Val::Tuple(id) }}"
                    ),
                    Ty::Val,
                ))
            }
            Form::Dict => {
                let seq = &self.program.nodes[self.program.children(node)[0]];
                if !self.program.children(seq).is_empty() {
                    return None;
                }
                self.add_ops(1);
                Some(("rt.new_dict()".into(), Ty::Val))
            }
            Form::Bracket => self.emit_expr(self.program.children(node)[0], indent),
            Form::Call => {
                let callee = &self.program.nodes[self.program.children(node)[0]];
                let args = self
                    .program
                    .children(&self.program.nodes[self.program.children(node)[1]]);
                // Method call: obj.method(args)
                if let Form::Binary { op, .. } = &callee.form
                    && op == "."
                    && let Form::Name(method) =
                        self.program.nodes[self.program.children(callee)[1]].form
                {
                    let method = &self.program.words[method];
                    if !PURE_METHODS.contains(&method) || args.len() != 1 {
                        return None;
                    }
                    let (oe, ot) = self.emit_expr(self.program.children(callee)[0], indent)?;
                    if ot != Ty::Val {
                        return None;
                    }
                    let (ae, at) = self.emit_expr(args[0], indent)?;
                    self.add_ops(1);
                    match method {
                        "append" => {
                            let av = Self::box_val(&ae, at);
                            let _ = writeln!(self.out, "{indent}rt.list_append({oe}, {av});");
                            return Some(("Val::None".into(), Ty::Val));
                        }
                        "add" => {
                            let an = Self::unbox_num(&ae, at);
                            let _ = writeln!(self.out, "{indent}rt.set_add({oe}, {an});");
                            return Some(("Val::None".into(), Ty::Val));
                        }
                        _ => return None,
                    }
                }
                let Form::Name(name) = callee.form else {
                    return None;
                };
                let name = &self.program.words[name];
                if PURE_BUILTINS.contains(&name) {
                    match name {
                        "len" if args.len() == 1 => {
                            let (ae, at) = self.emit_expr(args[0], indent)?;
                            if at != Ty::Val {
                                return None;
                            }
                            self.add_ops(1);
                            return Some((format!("rt.len_of({ae})"), Ty::Num));
                        }
                        "abs" if args.len() == 1 => {
                            let (ae, at) = self.emit_expr(args[0], indent)?;
                            self.add_ops(1);
                            let an = Self::unbox_num(&ae, at);
                            return Some((format!("({an}).abs()"), Ty::Num));
                        }
                        "min" | "max" if args.len() == 2 => {
                            let (a, at) = self.emit_expr(args[0], indent)?;
                            let (b, bt) = self.emit_expr(args[1], indent)?;
                            self.add_ops(1);
                            let an = Self::unbox_num(&a, at);
                            let bn = Self::unbox_num(&b, bt);
                            let m = if name == "min" { "min" } else { "max" };
                            return Some((format!("({an}).{m}({bn})"), Ty::Num));
                        }
                        "list" if args.is_empty() => {
                            self.add_ops(1);
                            return Some(("rt.new_list(vec![])".into(), Ty::Val));
                        }
                        "set" if args.is_empty() => {
                            self.add_ops(1);
                            return Some(("rt.new_set()".into(), Ty::Val));
                        }
                        "dict" if args.is_empty() => {
                            self.add_ops(1);
                            return Some(("rt.new_dict()".into(), Ty::Val));
                        }
                        "quick_print" | "print" => {
                            let mut vals = Vec::new();
                            for &a in args {
                                let (ae, at) = self.emit_expr(a, indent)?;
                                vals.push(Self::box_val(&ae, at));
                            }
                            let _ = writeln!(self.out, "{indent}rt.print(&[{}]);", vals.join(", "));
                            return Some(("Val::None".into(), Ty::Val));
                        }
                        _ => return None,
                    }
                }
                if !self.funcs.contains_key(name) {
                    return None;
                }
                let sig = self.fn_sigs.get(name)?.clone();
                if args.len() != sig.len() {
                    return None;
                }
                let mut call_args = Vec::with_capacity(args.len());
                for &a in args {
                    let (ae, at) = self.emit_expr(a, indent)?;
                    call_args.push(Self::unbox_num(&ae, at));
                }
                if !self.current_game_rules {
                    self.add_ops(1);
                }
                // Flush pending ops before the call so recursive calls stay accurate.
                self.flush_ops(indent);
                let args_str = call_args.join(", ");
                if args_str.is_empty() {
                    Some((format!("fn_{name}(rt, g)"), Ty::Num))
                } else {
                    Some((format!("fn_{name}(rt, g, {args_str})"), Ty::Num))
                }
            }
            _ => None,
        }
    }

    fn box_val(expr: &str, ty: Ty) -> String {
        match ty {
            Ty::Val => expr.to_string(),
            Ty::Num => format!("Val::Num({expr})"),
            Ty::Bool => format!("Val::Bool({expr})"),
        }
    }

    fn unbox_num(expr: &str, ty: Ty) -> String {
        match ty {
            Ty::Num => expr.to_string(),
            Ty::Val => format!("({expr}).num()"),
            Ty::Bool => format!("(if {expr} {{ 1.0 }} else {{ 0.0 }})"),
        }
    }

    fn unbox_bool(expr: &str, ty: Ty) -> String {
        match ty {
            Ty::Bool => expr.to_string(),
            Ty::Num => format!("(({expr}) != 0.0)"),
            Ty::Val => format!("({expr}).truth()"),
        }
    }

    fn num_bin(op: &str, l: &str, r: &str) -> String {
        match op {
            "+" => format!("(({l}) + ({r}))"),
            "-" => format!("(({l}) - ({r}))"),
            "*" => format!("(({l}) * ({r}))"),
            "/" => format!("{{ let __d = ({r}); if __d == 0.0 {{ fallback(); }} ({l}) / __d }}"),
            "//" => format!("tfwr_floor_div({l}, {r})"),
            "%" => format!("tfwr_mod({l}, {r})"),
            "**" => format!("({l}).powf({r})"),
            _ => String::new(),
        }
    }
}
