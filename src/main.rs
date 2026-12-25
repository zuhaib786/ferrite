//! `ferrite <dir>`: a line-at-a-time REPL over one engine. Spec: `exercises/c1-4.md`, R5.
//!
//! It's a client of the crate's API, nothing more: it touches files only through `Engine`.

use std::io::{self, BufRead};
use std::process::ExitCode;

use ferrite::{Engine, RealStorage};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(dir), None) = (args.next(), args.next()) else {
        eprintln!("usage: ferrite <dir>");
        return ExitCode::FAILURE;
    };

    // `RealStorage` needs an existing directory, so a missing one fails here, at the lock,
    // and nothing is created.
    let mut engine = match Engine::open(RealStorage::new(&dir)) {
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
