//! C4-3: `ferrite simulate`.
//!
//! Spec: `exercises/c4-3.md`. Run with `cargo test --test c4_3`.

use std::process::Command;

use ferrite::simulator::Bug;

/// Runs `ferrite simulate` and returns whether it succeeded, its stdout and its stderr.
fn simulate(flags: &str) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ferrite"))
        .arg("simulate")
        .args(flags.split_whitespace())
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn r1_a_seed_runs_and_says_what_it_did() {
    let (ok, out, _) = simulate("--seed 12345");
    assert!(ok, "{out}");
    assert!(out.starts_with("seed 12345: ok, digest "), "{out}");
    assert!(out.contains(" writes acknowledged"), "{out}");
    assert_eq!(simulate("--seed 12345").1, out, "one seed, one run");
    assert_ne!(simulate("--seed 12346").1, out);
}

#[test]
fn r1_many_seeds() {
    let (ok, out, _) = simulate("--seed 100 --count 50");
    assert!(ok, "{out}");
    assert!(out.starts_with("50 seeds from 100: ok\n"), "{out}");
}

#[test]
fn r1_the_whole_trace() {
    let (ok, out, _) = simulate("--seed 7 --trace");
    assert!(ok);
    assert!(out.starts_with("== life 1\nlock"), "{out}");
}

#[test]
fn r2_a_planted_bug_is_caught_printed_and_replayed() {
    for (name, _) in Bug::ALL {
        let (ok, out, _) = simulate(&format!("--count 20 --bug {name}"));
        assert!(!ok, "{name} wasn't caught: {out}");
        assert!(out.contains(" FAILED: "), "{out}");

        // The last line is the command that replays it.
        let replay = out.lines().last().unwrap();
        let flags = replay
            .strip_prefix("replay it: ferrite simulate ")
            .unwrap_or_else(|| panic!("{out}"));
        assert_eq!(simulate(flags), (false, out, String::new()), "{name}");
    }
}

#[test]
fn r3_anything_else_is_refused() {
    for flags in [
        "--seed",
        "--seed x",
        "--seed -1",
        "--count 0",
        "--bug",
        "--bug nonsense",
        "extra",
    ] {
        let (ok, out, err) = simulate(flags);
        assert!(!ok && out.is_empty(), "{flags}: {out}");
        assert!(err.starts_with("usage: ferrite simulate"), "{flags}: {err}");
        assert!(err.contains("no-wal-sync"), "{flags}: {err}");
    }
}
