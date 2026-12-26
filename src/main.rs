//! `ferrite <dir>`: a line-at-a-time REPL over one engine. Spec: `exercises/c1-4.md`, R5.
//!
//! It's a client of the crate's API, nothing more: it touches files only through `Engine`.
//!
//! `ferrite simulate`: runs the simulator, which touches no files at all. Spec: `exercises/c4-3.md`.

use std::io::{self, BufRead};
use std::process::ExitCode;

use ferrite::simulator::{self, Bug, Config, Report};
use ferrite::{Engine, RealStorage};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = match args.as_slice() {
        [command, flags @ ..] if command == "simulate" => return simulate(flags),
        [dir] => dir,
        _ => {
            eprintln!("usage: ferrite <dir>\n       {SIMULATE_USAGE}");
            return ExitCode::FAILURE;
        }
    };

    // `RealStorage` needs an existing directory, so a missing one fails here, at the lock,
    // and nothing is created.
    let mut engine = match Engine::open(RealStorage::new(dir)) {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("ferrite: can't open {dir}: {e}");
            return ExitCode::FAILURE;
        }
    };

    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            // `println!` goes through a line-buffered stdout, so each line is flushed before
            // the next command runs. An `ok` is printed only once the write has returned `Ok`.
            ["put", key, value] => match engine.put(key.as_bytes(), value.as_bytes()) {
                Ok(()) => println!("ok"),
                Err(e) => println!("error: {e}"),
            },
            ["quit"] => break,
            ["get", key] => match engine.get(key.as_bytes()) {
                Ok(Some(value)) => println!("{}", String::from_utf8_lossy(&value)),
                Ok(None) => println!("(not found)"),
                Err(e) => println!("error: {e}"),
            },
            ["del", key] => match engine.delete(key.as_bytes()) {
                Ok(()) => println!("ok"),
                Err(e) => println!("error: {e}"),
            },
            ["compact"] => match engine.compact() {
                Ok(()) => println!("ok"),
                Err(e) => println!("error: {e}"),
            },
            _ => println!(
                "error: unknown command (expected `put <key> <value>`, `get <key>`, `del <key>`, `compact` or `quit`)"
            ),
        }
    }

    // `quit` and the end of input both end up here.
    match engine.close() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ferrite: close: {e}");
            ExitCode::FAILURE
        }
    }
}

const SIMULATE_USAGE: &str = "ferrite simulate [--seed <n>] [--count <n>] [--bug <name>] [--trace]";

/// How much of a failed run's trace is printed without `--trace`.
const TRACE_TAIL: usize = 30;

struct Simulate {
    seed: u64,
    count: u64,
    bug: Option<(&'static str, Bug)>,
    trace: bool,
}

/// Runs `count` seeds from `seed` on, and stops at the first that breaks the contract.
fn simulate(flags: &[String]) -> ExitCode {
    let Some(options) = parse_simulate(flags) else {
        let bugs: Vec<&str> = Bug::ALL.iter().map(|(name, _)| *name).collect();
        eprintln!("usage: {SIMULATE_USAGE}\nbugs: {}", bugs.join(", "));
        return ExitCode::FAILURE;
    };
    let config = Config {
        bug: options.bug.map(|(_, bug)| bug),
        ..Config::default()
    };
    let mut total = Report::default();
    for seed in (options.seed..).take(options.count as usize) {
        match simulator::run(seed, config) {
            Ok(report) => {
                if options.trace {
                    println!("{}", report.trace.join("\n"));
                }
                total.lives += report.lives;
                total.acknowledged += report.acknowledged;
                total.unknown += report.unknown;
                total.faults += report.faults;
                total.power_losses += report.power_losses;
                total.digest = report.digest;
            }
            Err(failure) => {
                let hidden = match options.trace {
                    true => 0,
                    false => failure.trace.len().saturating_sub(TRACE_TAIL),
                };
                if hidden > 0 {
                    println!("({hidden} earlier calls; --trace shows them)");
                }
                println!("{}", failure.trace[hidden..].join("\n"));
                println!("\nseed {seed} FAILED: {}", failure.what);
                let bug = options.bug.map(|(name, _)| format!(" --bug {name}"));
                println!(
                    "replay it: ferrite simulate --seed {seed}{}",
                    bug.unwrap_or_default()
                );
                return ExitCode::FAILURE;
            }
        }
    }
    let Report {
        lives,
        acknowledged,
        unknown,
        faults,
        power_losses,
        digest,
        ..
    } = total;
    match options.count {
        1 => println!("seed {}: ok, digest {digest:08x}", options.seed),
        n => println!("{n} seeds from {}: ok", options.seed),
    }
    println!(
        "{lives} lives, {acknowledged} writes acknowledged, {unknown} with an unknown outcome, \
         {faults} calls failed or died in, {power_losses} power losses"
    );
    ExitCode::SUCCESS
}

/// `None` for anything it doesn't understand.
fn parse_simulate(flags: &[String]) -> Option<Simulate> {
    let mut options = Simulate {
        seed: 0,
        count: 1,
        bug: None,
        trace: false,
    };
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--seed" => options.seed = flags.next()?.parse().ok()?,
            "--count" => options.count = flags.next()?.parse().ok().filter(|n| *n > 0)?,
            "--bug" => {
                let wanted = flags.next()?;
                options.bug = Some(*Bug::ALL.iter().find(|(name, _)| name == wanted)?);
            }
            "--trace" => options.trace = true,
            _ => return None,
        }
    }
    Some(options)
}
