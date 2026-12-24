//! Compares pitot, with the recorder off and on, to the system's shells.
//!
//! ```text
//! cargo bench --bench shells              # everything
//! cargo bench --bench shells -- resume    # workloads whose name contains "resume"
//! ```
//!
//! Each script runs once per shell per round, in rotation, so that slow drift
//! of the machine affects all shells alike. The table shows the median and, in
//! brackets, the fastest and slowest round. Times include shell start-up.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const ROUNDS: usize = 11;

struct Workload {
    name: &'static str,
    script: String,
}

fn repeat(command: &str, times: usize) -> String {
    format!("{command}\n").repeat(times)
}

fn workloads() -> Vec<Workload> {
    let w = |name, script: String| Workload { name, script };
    vec![
        w("start and exit", ":".into()),
        w("500 commands", repeat("/bin/true", 500)),
        w(
            "200 two-stage pipelines",
            repeat("/bin/true | /bin/true", 200),
        ),
        w(
            "1 GiB, 2 stages, 128 KiB writes",
            "dd if=/dev/zero bs=131072 count=8192 2>/dev/null | cat >/dev/null".into(),
        ),
        w(
            "1 GiB, 5 stages, 128 KiB writes",
            "dd if=/dev/zero bs=131072 count=8192 2>/dev/null | cat | cat | cat | cat >/dev/null"
                .into(),
        ),
        w(
            "1M writes of 64 bytes",
            "dd if=/dev/zero bs=64 count=1000000 2>/dev/null | cat >/dev/null".into(),
        ),
        w(
            "sort and count 2M lines",
            "seq 2000000 | awk '{ print $1 % 1000 }' | sort | uniq -c | sort -rn | head -3".into(),
        ),
    ]
}

fn time(shell: &str, env: &str, script: &str) -> Duration {
    let start = Instant::now();
    let status = Command::new(shell)
        .args(["-c", script])
        .env("PITOT_FLIGHT", env)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .expect("cannot start a shell");
    assert!(status.success(), "{shell} failed on: {script}");
    start.elapsed()
}

fn summary(mut times: Vec<Duration>) -> String {
    times.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let (min, mid, max) = (times[0], times[times.len() / 2], times[times.len() - 1]);
    format!("{:.1} ms ({:.1}-{:.1})", ms(mid), ms(min), ms(max))
}

fn compare_shells(filter: &str) {
    let pitot = env!("CARGO_BIN_EXE_pitot");
    let shells = [
        ("sh", "/bin/sh", "off"),
        ("bash", "bash", "off"),
        ("pitot, recorder off", pitot, "off"),
        ("pitot, recorder on", pitot, "on"),
    ];
    let names: Vec<&str> = shells.iter().map(|s| s.0).collect();
    println!("| workload | {} |", names.join(" | "));
    println!("|---|{}", "---:|".repeat(shells.len()));
    for w in workloads().iter().filter(|w| w.name.contains(filter)) {
        let mut times = vec![Vec::new(); shells.len()];
        for _ in 0..ROUNDS {
            for (times, (_, shell, env)) in times.iter_mut().zip(shells) {
                times.push(time(shell, env, &w.script));
            }
        }
        let cells: Vec<String> = times.into_iter().map(summary).collect();
        println!("| {} | {} |", w.name, cells.join(" | "));
    }
}

/// What the recorder is for: changing the last stage of a slow pipeline.
fn resume(filter: &str) {
    let name = "resume";
    if !name.contains(filter) {
        return;
    }
    let pitot = env!("CARGO_BIN_EXE_pitot");
    let slow = "seq 2000000 | awk '{ print $1 % 1000 }' | sort";
    let first = format!("{slow} | uniq -c | wc -l\n");
    let rerun = format!("{first}{slow} | uniq -c | sort -rn | wc -l");
    let resumed = format!("{first}resume 3 | uniq -c | sort -rn | wc -l");
    let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..ROUNDS {
        a.push(time(pitot, "on", &first));
        b.push(time(pitot, "on", &rerun));
        c.push(time(pitot, "on", &resumed));
    }
    println!("\n| editing the end of a pipeline | total time |");
    println!("|---|---:|");
    println!("| first run only | {} |", summary(a));
    println!(
        "| first run, then the edited pipeline again | {} |",
        summary(b)
    );
    println!("| first run, then `resume 3 \\| ...` | {} |", summary(c));
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let filter = args.iter().find(|a| !a.starts_with('-'));
    let filter = filter.map_or("", String::as_str);
    compare_shells(filter);
    resume(filter);
}
