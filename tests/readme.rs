//! Runs every `console` block in the README on a pseudo-terminal and compares
//! the output, so that the documentation cannot drift away from what the shell
//! does. A line `^Z` in the output means that Ctrl-Z is pressed there.
//!
//! What differs from run to run is masked: measured times (so the wall, cpu and
//! busy columns of `flight` are not compared) and process IDs.

mod common;
use common::Pty;

/// Replaces durations such as `12ms`, `2.08s` and `<3ms` with `T` and the PID in
/// `[1] 4711` with `PID`, and joins runs of blanks, because columns are padded.
fn mask(text: &str) -> Vec<String> {
    let is_time = |w: &str| {
        let w = w.trim_start_matches('<');
        let digits = w.strip_suffix("ms").or_else(|| w.strip_suffix('s'));
        digits.is_some_and(|d| {
            d.starts_with(|c: char| c.is_ascii_digit()) && d.parse::<f64>().is_ok()
        })
    };
    let lines = text.lines().map(|line| {
        let mut words: Vec<&str> = line.split_whitespace().collect();
        if let [job, pid] = words.as_mut_slice()
            && job.starts_with('[')
            && pid.parse::<u32>().is_ok()
        {
            *pid = "PID";
        }
        let masked = words.iter().map(|w| if is_time(w) { "T" } else { w });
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
    // Side by side, because the examples contain real delays.
    std::thread::scope(|s| {
        for block in blocks {
            s.spawn(|| run(block));
        }
    });
}

fn run(block: &str) {
    let home = tempfile::tempdir().unwrap();
    let demo = concat!(env!("CARGO_MANIFEST_DIR"), "/demo");
    std::os::unix::fs::symlink(demo, home.path().join("demo")).unwrap();
    let mut pty = Pty::start_in(home, &[]);
    for (command, expected) in session(block) {
        pty.line(&command);
        pty.expect("\r\n"); // the end of the echoed line
        if expected.lines().any(|l| l == "^Z") {
            let stages: Vec<&str> = command.split(" | ").collect();
            pty.await_foreground(&stages);
            pty.send("\x1a");
        }
        // The line editor sends this code just before every prompt.
        let out = pty.expect("\x1b[?2004h");
        pty.expect("$ ");
        assert_eq!(mask(&out), mask(&expected), "$ {command}\n{out}");
    }
}
