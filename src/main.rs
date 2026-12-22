use std::{
    env,
    fs::File,
    io::{BufReader, BufWriter, Write},
    process::ExitCode,
};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod cli;
mod extract;
mod ui;

fn main() -> ExitCode {
    let work = tfwr_sim::run::roomy_thread().spawn(run);
    work.expect("a thread").join().unwrap_or(ExitCode::FAILURE)
}

fn run() -> ExitCode {
    // Release builds abort on panic. Exit with the code an unwinding panic
    // gives instead, so a closed pipe (`tfwr-sim ... | head`) or a bug does
    // not raise SIGABRT and leave a core dump.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        report(info);
        std::process::exit(101);
    }));
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [command, assets, binding, request, count, options @ ..] if command == "run-batch" => {
            let result = (|| {
                let count = count.parse().map_err(|_| "invalid batch count")?;
                let workers = match options {
                    [] => 1,
                    [flag, value] if flag == "--jobs" => {
                        value.parse().map_err(|_| "invalid worker count")?
                    }
                    _ => return Err("expected optional --jobs N".into()),
                };
                tfwr_sim::run::batch_with_workers(
                    assets.as_ref(),
                    binding.as_ref(),
                    request.as_ref(),
                    count,
                    workers,
                )
            })();
            match result {
                Ok(report) => write_report(&report, ExitCode::SUCCESS),
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::FAILURE
                }
            }
        }
        [command, assets, binding, fixture] if command == "benchmark-runtime" => {
            match tfwr_sim::benchmark::execute(assets.as_ref(), binding.as_ref(), fixture.as_ref())
            {
                Ok(result) => write_report(&result, ExitCode::SUCCESS),
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::FAILURE
                }
            }
        }
        [command, assets, binding, request] if command == "run" => {
            match tfwr_sim::run::execute(assets.as_ref(), binding.as_ref(), request.as_ref()) {
                Ok(result) => {
                    let code = if result["status"] == "finished" {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    };
                    write_report(&result, code)
                }
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::FAILURE
                }
            }
        }
        [command, assets, binding, fixture, reference] if command == "verify-runtime" => {
            match tfwr_sim::verify_runtime::verify(
                assets.as_ref(),
                binding.as_ref(),
                fixture.as_ref(),
                reference.as_ref(),
            ) {
                Ok(checks) => {
                    println!("PASS: {checks} scheduler snapshots");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("FAIL: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        [command, assets, binding, fixture, reference]
            if command == "verify-world" || command == "verify-mining" =>
        {
            let verify = if command == "verify-world" {
                tfwr_sim::verify_world::verify
            } else {
                tfwr_sim::underground::verify::actions
            };
            match verify(
                assets.as_ref(),
                binding.as_ref(),
                fixture.as_ref(),
                reference.as_ref(),
            ) {
                Ok(checks) => {
                    println!("PASS: {checks} world snapshots");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("FAIL: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        [command, path]
            if matches!(
                command.as_str(),
                "verify"
                    | "verify-lexer"
                    | "verify-parser"
                    | "verify-streams"
                    | "verify-values"
                    | "verify-vm"
                    | "verify-math"
                    | "verify-noise"
                    | "verify-case"
                    | "verify-format"
                    | "verify-collation"
            ) =>
        {
            let result = File::open(path)
                .map_err(|e| e.to_string())
                .and_then(|file| match command.as_str() {
                    "verify" => tfwr_sim::verify::verify(BufReader::new(file)),
                    "verify-lexer" => tfwr_sim::verify_lexer::verify(BufReader::new(file)),
                    "verify-parser" => tfwr_sim::verify_parser::verify(BufReader::new(file)),
                    "verify-streams" => tfwr_sim::verify_streams::verify(BufReader::new(file)),
                    "verify-values" => tfwr_sim::value::verify::verify(BufReader::new(file)),
                    "verify-math" => tfwr_sim::verify_math::verify(BufReader::new(file)),
                    "verify-noise" => tfwr_sim::verify_noise::verify(BufReader::new(file)),
                    "verify-case" => tfwr_sim::verify_case::verify(BufReader::new(file)),
                    "verify-format" => tfwr_sim::verify_format::verify(BufReader::new(file)),
                    "verify-collation" => tfwr_sim::verify_collation::verify(BufReader::new(file)),
                    _ => tfwr_sim::verify_vm::verify(BufReader::new(file)),
                });
            match result {
                Ok(result) => {
                    println!("PASS: {} compatibility assertions", result.assertions);
                    for (category, count) in result.categories {
                        println!("{category}: {count}");
                    }
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("FAIL: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => cli::dispatch(&args),
    }
}

fn write_report(report: &serde_json::Value, code: ExitCode) -> ExitCode {
    write_output(code, |output| {
        serde_json::to_writer(output, report).map_err(std::io::Error::other)
    })
}

/// Writes a line to the standard output. The result is `code` if that works.
fn write_output(
    code: ExitCode,
    write: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
) -> ExitCode {
    let mut output = BufWriter::new(std::io::stdout().lock());
    if let Err(error) = write(&mut output)
        .and_then(|()| output.write_all(b"\n"))
        .and_then(|()| output.flush())
    {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    code
}
