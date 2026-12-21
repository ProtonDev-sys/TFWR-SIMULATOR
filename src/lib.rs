//! Standalone headless script interpreter and base/Mining simulation engine.
//! No game DLLs, managed runtime or renderer are linked.
//!
//! The compatibility modules are tested against a separate original-runtime oracle.
//! Passing those tests does not certify complete game simulation.

pub mod aot;
pub mod assets;
pub mod ast;
pub mod ast_trace;
pub mod benchmark;
pub mod crops;
pub mod decimal;
pub mod drone;
pub mod farm;
pub mod fxhash;
pub mod host;
pub mod lexer;
pub mod live;
pub mod mining;
pub mod name;
pub mod numeric;
pub mod parse;
pub mod random;
pub mod run;
pub mod runtime;
pub mod script;
mod simd;
pub mod stock;
pub mod streams;
pub mod surface;
pub mod timer_queue;
pub mod underground;
mod unicode_bmp;
pub mod value;
pub mod verify;
pub mod verify_lexer;
pub mod verify_parser;
pub mod verify_runtime;
pub mod verify_streams;
pub mod verify_vm;
pub mod vm;
pub mod world;

pub mod exact_math;
mod exact_math_tables;
pub mod verify_math;

pub mod opensimplex;
mod opensimplex_tables;
pub mod verify_noise;

pub mod case;
mod case_bmp;
pub mod verify_case;

pub mod format;
pub mod verify_format;
pub mod verify_world;

pub mod collation;
mod collation_tables;
pub mod verify_collation;

pub mod board;

pub mod verify_board;
