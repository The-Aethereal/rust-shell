//! Runs every `console` block in the README and compares the output, so that
//! the documentation cannot drift away from what the shell does.
//!
//! Only measured times are masked. They differ from run to run, so in the
//! `flight` table the wall, cpu and busy columns are not compared.

mod common;
use common::Pty;

/// Replaces durations such as `12ms`, `2.08s` and `<3ms` with `T`, and joins
/// runs of blanks, because the columns are padded.
fn mask(text: &str) -> Vec<String> {
    let is_time = |w: &str| {
        let w = w.trim_start_matches('<');
        let digits = w.strip_suffix("ms").or_else(|| w.strip_suffix('s'));
        digits.is_some_and(|d| {
            d.starts_with(|c: char| c.is_ascii_digit()) && d.parse::<f64>().is_ok()
        })
    };
    let lines = text.lines().map(|line| {
        let words = line.split_whitespace();
        let masked = words.map(|w| if is_time(w) { "T" } else { w });
        masked.collect::<Vec<_>>().join(" ")
    });
    lines.filter(|l| !l.is_empty()).collect()
}

/// Splits a session into commands and their expected output.
fn session(block: &str) -> Vec<(String, String)> {
    let mut steps: Vec<(String, String)> = Vec::new();
    for line in block.lines() {
        if let Some(command) = line.strip_prefix("$ ") {
            steps.push((command.into(), String::new()));
        } else if let Some((_, out)) = steps.last_mut() {
            *out += line;
            *out += "\n";
        }
    }
    steps
}

#[test]
fn console_blocks_are_real() {
    let readme = include_str!("../README.md");
    let blocks: Vec<&str> = readme
        .split("```console\n")
        .skip(1)
        .map(|rest| rest.split("```").next().unwrap())
        .collect();
    assert!(!blocks.is_empty());
    for block in blocks {
        let home = tempfile::tempdir().unwrap();
        let demo = concat!(env!("CARGO_MANIFEST_DIR"), "/demo");
        std::os::unix::fs::symlink(demo, home.path().join("demo")).unwrap();
        let mut pty = Pty::start_in(home, &[]);
        for (command, expected) in session(block) {
            let out = pty.run(&command);
            let out = &out[..out.rfind('<').unwrap()]; // without the status
            assert_eq!(mask(out), mask(&expected), "$ {command}\n{out}");
        }
    }
}
