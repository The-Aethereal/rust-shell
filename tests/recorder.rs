//! The flight recorder, end to end: `flight`, `peek`, `resume`, and the relay
//! process that carries the data between recorded stages.

mod common;
use common::{Out, Pty, eventually, run_command, sh_recorded, shell};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const NOTHING_RECORDED: &str = "pitot: flight: no pipeline has been recorded \
     (the recorder is off; turn it on with `flight on`)\n";

/// Runs a script with the recorder on, in `dir`, which is also its TMPDIR.
fn run_in(dir: &Path, script: &str) -> Out {
    let mut cmd = Command::new(shell());
    cmd.current_dir(dir)
        .env("TMPDIR", dir)
        .env("PITOT_FLIGHT", "on");
    run_command(cmd, script.as_bytes())
}

/// Runs a script with PITOT_FLIGHT set to `value`, or not set.
fn run_with(value: Option<&str>, script: &str) -> Out {
    let mut cmd = Command::new(shell());
    cmd.env_remove("PITOT_FLIGHT");
    if let Some(value) = value {
        cmd.env("PITOT_FLIGHT", value);
    }
    run_command(cmd, script.as_bytes())
}

/// One line of the table that `flight` prints.
#[derive(Debug)]
struct Row {
    exit: String,
    wall: Duration,
    cpu: Duration,
    busy: Duration,
    input: String,
    output: String,
    command: String,
}

#[derive(Debug)]
struct Report {
    rows: Vec<Row>,
    /// Everything after the table.
    notes: String,
}

impl Report {
    /// Exit, in, out and command of each stage: what does not depend on timing.
    fn facts(&self) -> Vec<[&str; 4]> {
        self.rows
            .iter()
            .map(|r| [&*r.exit, &*r.input, &*r.output, &*r.command])
            .collect()
    }

    #[track_caller]
    fn assert_note(&self, note: &str) {
        assert!(self.notes.contains(note), "no {note:?} in {self:#?}");
    }
}

/// Parses the last report in some output.
fn report(out: &str) -> Report {
    let table = out.rfind(" #  exit").expect("no report in the output");
    let mut rows = Vec::new();
    let mut notes = String::new();
    for line in out[table..].lines().skip(1) {
        let number = line.get(..2).and_then(|n| n.trim().parse().ok());
        if number == Some(rows.len() + 1) {
            let col = |from: usize, to: usize| line[from..to].trim().to_string();
            rows.push(Row {
                exit: col(4, 13),
                wall: time(&col(14, 22)),
                cpu: time(&col(23, 31)),
                busy: time(&col(32, 40)),
                input: col(41, 51),
                output: col(52, 62),
                command: line[64..].to_string(),
            });
        } else {
            notes += line;
            notes.push('\n');
        }
    }
    Report { rows, notes }
}

/// Runs one pipeline and returns what `flight` says about it.
fn flight(pipeline: &str) -> Report {
    report(&sh_recorded(&format!("{pipeline}\nflight\n")).stdout)
}

fn time(s: &str) -> Duration {
    let s = s.trim_start_matches('<');
    let (number, unit) = match s.strip_suffix("ms") {
        Some(n) => (n, 0.001),
        None => (s.strip_suffix('s').unwrap(), 1.0),
    };
    Duration::from_secs_f64(number.parse::<f64>().unwrap() * unit)
}

/// The size in MiB of something like `476.8 MiB`.
fn mib(s: &str) -> f64 {
    let (number, unit) = s.split_once(' ').unwrap();
    let factor = match unit {
        "GiB" => 1024.0,
        "MiB" => 1.0,
        _ => 0.0,
    };
    number.parse::<f64>().unwrap() * factor
}

/// A non-interactive shell that the test talks to one line at a time.
struct Live {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Live {
    fn start(dir: &Path) -> Live {
        let mut child = Command::new(shell())
            .current_dir(dir)
            .env("LC_ALL", "C")
            .env("PITOT_FLIGHT", "on")
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            stdout
                .lines()
                .map_while(Result::ok)
                .try_for_each(|l| tx.send(l))
        });
        let stdin = child.stdin.take().unwrap();
        Live {
            child,
            stdin,
            lines,
        }
    }

    /// Sends a line without waiting for it to finish.
    fn send(&mut self, line: &str) {
        writeln!(self.stdin, "{line}\necho \"<$?>\"").unwrap();
    }

    /// Returns the output of the line sent last, and its status.
    fn finish(&mut self) -> (String, i32) {
        let mut out = String::new();
        loop {
            let line = self.lines.recv_timeout(Duration::from_secs(20));
            let line = line.expect("the shell hangs or has died");
            if let Some(status) = line.strip_prefix('<').and_then(|l| l.strip_suffix('>')) {
                return (out, status.parse().unwrap());
            }
            out += &line;
            out.push('\n');
        }
    }

    fn run(&mut self, line: &str) -> (String, i32) {
        self.send(line);
        self.finish()
    }

    /// The shell's child processes, zombies included.
    fn children(&self) -> Vec<Process> {
        let me = self.child.id();
        processes().into_iter().filter(|p| p.parent == me).collect()
    }

    /// The relays. Without job control, only they lead a process group.
    fn relays(&self) -> Vec<Process> {
        let mut found = self.children();
        found.retain(|p| p.id == p.group && !p.zombie);
        found
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        // The whole group, so that endless pipelines end too.
        unsafe { libc::kill(-self.child.id().cast_signed(), libc::SIGKILL) };
        let _ = self.child.wait();
    }
}

struct Process {
    id: u32,
    parent: u32,
    group: u32,
    rss_kib: u64,
    zombie: bool,
}

fn processes() -> Vec<Process> {
    let columns = ["pid=", "ppid=", "pgid=", "rss=", "stat="];
    let mut ps = Command::new("ps");
    ps.arg("-A").args(columns.iter().flat_map(|c| ["-o", c]));
    let out = String::from_utf8(ps.output().unwrap().stdout).unwrap();
    let parse = |line: &str| {
        let mut words = line.split_whitespace();
        let mut number = || words.next()?.parse::<u64>().ok();
        let mut id = || number()?.try_into().ok();
        let (id, parent, group) = (id()?, id()?, id()?);
        Some(Process {
            id,
            parent,
            group,
            rss_kib: number()?,
            zombie: words.next()?.starts_with('Z'),
        })
    };
    out.lines().filter_map(parse).collect()
}

// What `flight` reports.

#[test]
fn byte_counts_and_statuses_are_exact() {
    let r = flight(r"printf 'a\nbb\nccc\n' | grep b | sh -c 'cat; exit 3'");
    assert_eq!(
        r.facts(),
        [
            ["0", "-", "9 B", r"printf 'a\nbb\nccc\n'"],
            ["0", "9 B", "3 B", "grep b"],
            ["3", "3 B", "-", "sh -c 'cat; exit 3'"],
        ]
    );
    r.assert_note("stage 3 (`sh -c 'cat; exit 3'`) exited with 3");

    let r = flight("sh -c 'cat; exit 7' < /dev/null | cat | sh -c 'cat; exit 255'");
    let exits: Vec<_> = r.rows.iter().map(|r| &*r.exit).collect();
    assert_eq!(exits, ["7", "0", "255"]);
}

#[test]
fn the_first_empty_stage_is_pointed_out() {
    let r = flight("seq 5 | cat | grep x | sort | cat");
    r.assert_note("first to pass nothing on: stage 3 (`grep x`)\n");
    assert_eq!(r.notes.matches("to pass nothing on").count(), 1, "{r:#?}");
}

/// A stage that ignores its empty input can start the data off again.
#[test]
fn only_one_stage_is_called_the_first_empty_one() {
    let r = flight("true | sh -c 'cat; echo hi' | grep z | cat");
    r.assert_note("first to pass nothing on: stage 1 (`true`)\n");
    assert_eq!(
        r.notes.matches("first to pass nothing on").count(),
        1,
        "{r:#?}"
    );
}

#[test]
fn a_stage_killed_by_a_signal() {
    let out = sh_recorded(
        "seq 3 | sh -c 'cat; kill -9 $$' | cat | cat\nflight\n\
         resume 1 | cat\necho $?\nresume 2 | cat\necho $?\nresume 3 | cat\necho $?\n",
    );
    assert_eq!(&out.stdout[..6], "1\n2\n3\n");
    assert!(out.stdout.ends_with("1\n2\n3\n0\n2\n2\n"), "{}", out.stdout);
    let r = report(&out.stdout);
    assert_eq!(r.rows[1].exit, "SIGKILL");
    assert_eq!(r.rows[1].output, "6 B");
    r.assert_note("(`sh -c 'cat; kill -9 $$'`) was killed by SIGKILL");
    r.assert_note("peek 2 is incomplete: stage 2 was killed by SIGKILL");
    r.assert_note("peek 3 is incomplete: stage 2's output was incomplete");
    assert!(!r.notes.contains("peek 1"), "{r:#?}");

    let out = sh_recorded("seq 3 | sh -c 'cat; kill -TERM $$'\necho $?\nflight\n");
    assert!(out.stdout.contains("\n143\n"));
    assert_eq!(report(&out.stdout).rows[1].exit, "SIGTERM");
}

#[test]
fn command_not_found_in_the_middle() {
    let out = sh_recorded("seq 3 | no-such-command | cat\necho $?\nflight\n");
    assert!(out.stdout.starts_with("0\n"));
    assert_eq!(out.stderr, "pitot: no-such-command: command not found\n");
    let r = report(&out.stdout);
    let [_, middle, last] = &r.rows[..] else {
        panic!("{r:#?}")
    };
    assert_eq!((&*middle.exit, &*middle.output), ("127", "0 B"));
    assert_eq!((&*last.exit, &*last.input), ("0", "0 B"));
    r.assert_note("stage 2 (`no-such-command`) exited with 127");
}

#[test]
fn stderr_sent_through_the_pipe_is_counted() {
    let out = sh_recorded("sh -c 'echo out; echo error >&2' 2>&1 | cat\nflight\npeek 1\n");
    assert!(out.stdout.ends_with("out\nerror\n"));
    assert_eq!(out.stderr, "");
    assert_eq!(report(&out.stdout).rows[0].output, "10 B");
}

#[test]
fn a_stage_that_writes_to_a_file_passes_nothing_on() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_in(dir.path(), "echo hi > f | cat\ncat f\nflight\n");
    assert!(out.stdout.starts_with("hi\n #"), "{}", out.stdout);
    let r = report(&out.stdout);
    assert_eq!((&*r.rows[0].exit, &*r.rows[0].output), ("0", "0 B"));
    assert_eq!((&*r.rows[1].exit, &*r.rows[1].input), ("0", "0 B"));
}

#[test]
fn a_file_written_by_the_last_stage_shows_what_was_added() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "old contents, soon gone").unwrap();
    let last = |script: &str| {
        let out = run_in(dir.path(), &format!("{script}\nflight\n"));
        report(&out.stdout).rows.pop().unwrap().output
    };
    assert_eq!(last("seq 3 | cat > f"), "6 B");
    assert_eq!(last("seq 4 | cat >> f"), "8 B");
    assert_eq!(last("F=f\nseq 5 | cat > $F"), "10 B");
    assert_eq!(last("seq 3 | cat > new"), "6 B");
    assert_eq!(last("seq 3 | cat > /dev/null"), "-");
}

/// The first redirection fails, so the second one never happens.
#[test]
fn a_file_the_last_stage_never_opened_is_not_its_output() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f"), "precious").unwrap();
    let out = run_in(dir.path(), "seq 3 | cat < missing > f\nflight\ncat f\n");
    assert!(out.stdout.ends_with("precious"));
    let r = report(&out.stdout);
    assert_eq!(r.rows[1].exit, "1");
    assert_ne!(r.rows[1].output, "8 B", "{r:#?}");
}

#[test]
fn twenty_stages() {
    let pipeline = format!("seq 1000 |{} wc -l", " cat |".repeat(18));
    let out = sh_recorded(&format!(
        "{pipeline}\nflight\npeek 19 | cksum\nseq 1000 | cksum\n"
    ));
    assert!(out.stdout.trim_start().starts_with("1000\n"));
    let (table, sums) = out.stdout.split_at(out.stdout.rfind("wc -l\n").unwrap());
    let sums: Vec<_> = sums.lines().rev().take(2).collect();
    assert_eq!(sums[0], sums[1]);
    let r = report(&format!("{table}wc -l\n"));
    assert_eq!(r.rows.len(), 20);
    for (i, row) in r.rows.iter().enumerate() {
        assert_eq!(row.exit, "0");
        assert_eq!(row.input, if i == 0 { "-" } else { "3.8 KiB" });
        assert_eq!(row.output, if i == 19 { "-" } else { "3.8 KiB" });
    }
}

// Naming the bottleneck. The stages that should not be named do next to
// nothing, so that a slow machine cannot change the answer.

#[test]
fn a_cpu_bound_middle_stage_is_the_bottleneck() {
    let r = flight("seq 20000 | awk '{for (i = 0; i < 1500; i++) x += i; print}' | tail -1");
    r.assert_note("bottleneck: stage 2 (`awk");
    let [first, awk, last] = &r.rows[..] else {
        panic!("{r:#?}")
    };
    assert!(awk.busy > 2 * first.busy.max(last.busy), "{r:#?}");
    assert!(awk.cpu > 2 * first.cpu.max(last.cpu), "{r:#?}");
    assert!(awk.cpu <= awk.wall + Duration::from_millis(100), "{r:#?}");
}

#[test]
fn a_sleeping_first_stage_is_the_bottleneck() {
    let r = flight("sleep 1.5 | cat | cat");
    r.assert_note("bottleneck: stage 1 (`sleep 1.5`)");
    assert!(r.rows[0].busy > Duration::from_secs(1), "{r:#?}");
    assert!(r.rows[1].busy < Duration::from_secs(1), "{r:#?}");
    assert!(r.rows[0].cpu < Duration::from_millis(500), "{r:#?}");
}

#[test]
fn a_slow_last_stage_is_the_bottleneck() {
    for writer in ["seq 3", "head -c 1000000 /dev/zero"] {
        let r = flight(&format!(
            "{writer} | cat | sh -c 'sleep 1.5; cat > /dev/null'"
        ));
        r.assert_note("bottleneck: stage 3 (`sh -c");
        assert!(r.rows[2].busy > Duration::from_secs(1), "{r:#?}");
        assert!(r.rows[1].busy < Duration::from_secs(1), "{r:#?}");
    }
}

/// Such a stage still makes the pipeline take as long as it does.
#[test]
fn a_stage_that_works_on_after_closing_its_output_is_the_bottleneck() {
    let r = flight("sh -c 'echo x; exec >&-; sleep 1.5' | cat");
    r.assert_note("bottleneck: stage 1");
    assert!(r.rows[0].busy > Duration::from_secs(1), "{r:#?}");
}

#[test]
fn a_stage_that_works_on_after_its_reader_left_is_the_bottleneck() {
    let r = flight("sleep 1.5 | true");
    r.assert_note("bottleneck: stage 1");
    assert!(r.rows[0].busy > Duration::from_secs(1), "{r:#?}");
}

// `peek`.

#[test]
fn peek_is_byte_identical() {
    // Bytes with no pattern that a buffer size could line up with.
    let mut x = 1_u32;
    let mut noise = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x.to_le_bytes()[0]
    };
    let large: Vec<u8> = (0..3_000_001).map(|_| noise()).collect();
    let samples: [&[u8]; 6] = [b"", b"\0", b"no newline", b"\n\n", b"a\0\xff\r\n\0", &large];
    let dir = tempfile::tempdir().unwrap();
    let read = |name: &str| std::fs::read(dir.path().join(name)).unwrap();
    for data in samples {
        std::fs::write(dir.path().join("data"), data).unwrap();
        let out = run_in(
            dir.path(),
            "cat data | cat | cat > through\npeek 1 > one\npeek 2 | cat > two\n\
             resume 2 | cat | cat > resumed\npeek 3 > three\n",
        );
        assert_eq!((&*out.stderr, out.status), ("", 0));
        for name in ["through", "one", "two", "resumed", "three"] {
            assert!(read(name) == data, "{name} differs, {} bytes", data.len());
        }
    }
}

#[test]
fn peek_rejects_bad_arguments() {
    let out = sh_recorded(
        "peek 1\necho $?\nseq 3 | cat | tail -1\n\
         peek 0\necho $?\npeek 3\necho $?\npeek 4\necho $?\npeek x\necho $?\npeek\necho $?\npeek 1 2\necho $?\n",
    );
    assert_eq!(out.stdout, "1\n3\n1\n1\n1\n1\n2\n2\n");
    assert_eq!(
        out.stderr,
        "pitot: peek: no pipeline has been recorded\n\
         pitot: peek: 0: expected a stage from 1 to 2\n\
         pitot: peek: stage 3 is the last one; its output was not kept\n\
         pitot: peek: 4: expected a stage from 1 to 2\n\
         pitot: peek: x: expected a stage from 1 to 2\n\
         pitot: usage: peek STAGE\npitot: usage: peek STAGE\n"
    );
}

#[test]
fn looking_at_a_recording_does_not_replace_it() {
    let out = sh_recorded(
        "seq 12 | grep 2\npeek 1 | grep 11 | cat\nflight | grep -c '^ 1 .*seq'\npeek 1 | tail -1\nflight\n",
    );
    assert!(
        out.stdout.starts_with("2\n12\n11\n1\n12\n #"),
        "{}",
        out.stdout
    );
    let r = report(&out.stdout);
    assert_eq!(r.rows[0].command, "seq 12");
    assert_eq!(r.rows[1].command, "grep 2");
}

// `resume`.

#[test]
fn resume_does_not_rerun_earlier_stages() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_in(
        dir.path(),
        "sh -c 'echo ran >> log1; seq 5' | sh -c 'echo ran >> log2; grep -v 3' | tail -1\n\
         resume 2 | sort -r | tail -2\nflight\n\
         resume 2 | head -1\nresume 1 | grep 3\ncat log1 log2\n",
    );
    assert_eq!(out.stderr, "");
    assert!(out.stdout.starts_with("5\n2\n1\n #"), "{}", out.stdout);
    assert!(out.stdout.ends_with("\n1\n3\nran\nran\n"), "{}", out.stdout);
    let r = report(&out.stdout);
    let commands: Vec<_> = r.facts().iter().map(|f| f[3].to_string()).collect();
    assert_eq!(r.rows.len(), 4);
    assert!(commands[0].ends_with("seq 5'  (reused)"));
    assert!(commands[1].ends_with("grep -v 3'  (reused)"));
    assert_eq!(commands[2..], ["sort -r", "tail -2"]);
    assert_eq!((&*r.rows[1].output, &*r.rows[2].input), ("8 B", "8 B"));
}

#[test]
fn stages_added_by_resume_can_be_resumed_from() {
    let out = sh_recorded(
        "seq 5 | grep -v 3 | tail -1\nresume 2 | sort -r | tail -1\nresume 3 | tail -2\nflight\npeek 3\n",
    );
    assert_eq!(out.stderr, "");
    assert!(out.stdout.starts_with("5\n1\n2\n1\n #"), "{}", out.stdout);
    assert!(out.stdout.ends_with("5\n4\n2\n1\n"), "{}", out.stdout);
    let r = report(&out.stdout);
    assert_eq!(
        r.facts(),
        [
            ["0", "-", "10 B", "seq 5  (reused)"],
            ["0", "10 B", "8 B", "grep -v 3  (reused)"],
            ["0", "8 B", "8 B", "sort -r  (reused)"],
            ["0", "8 B", "-", "tail -2"],
        ]
    );
}

#[test]
fn resume_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_in(
        dir.path(),
        "seq 5 | tail -1\nresume 1 | grep 4 > f &\nwait\ncat f\nflight\n",
    );
    assert!(out.stdout.starts_with("5\n4\n #"), "{}", out.stdout);
    let r = report(&out.stdout);
    assert_eq!(r.rows[1].command, "grep 4 > f");
    assert_eq!(r.rows[1].output, "2 B");
}

#[test]
fn a_refused_resume_runs_nothing_and_keeps_the_recording() {
    let usage = "usage: resume [--partial] STAGE | command ...";
    let not_first = "resume: must be the first stage of a pipeline";
    let dir = tempfile::tempdir().unwrap();
    for (line, message) in [
        ("resume 3 | touch ran", "resume: stage 3 is the last one"),
        (
            "resume 0 | touch ran",
            "resume: 0: expected a stage from 1 to 2",
        ),
        (
            "resume 4 | touch ran",
            "resume: 4: expected a stage from 1 to 2",
        ),
        ("resume -1 | touch ran", "resume: -1: expected a stage"),
        ("resume x | touch ran", "resume: x: expected a stage"),
        ("resume | touch ran", usage),
        ("resume 1 2 | touch ran", usage),
        ("resume --all 1 | touch ran", usage),
        ("touch ran | resume 1", not_first),
        ("resume 1 | resume 1", not_first),
        ("resume 1", usage),
        ("resume", usage),
        ("resume 1 &\nwait $!", usage),
    ] {
        let script = format!("seq 5 | grep 5 | tail -1\n{line}\necho $?\nflight\n");
        let out = run_in(dir.path(), &script);
        assert!(out.stdout.starts_with("5\n2\n #"), "{line}: {}", out.stdout);
        assert!(
            out.stderr.starts_with(&format!("pitot: {message}")),
            "{line}: {}",
            out.stderr
        );
        assert_eq!(out.stderr.lines().count(), 1, "{line}: {}", out.stderr);
        assert_eq!(report(&out.stdout).rows[0].command, "seq 5", "{line}");
        assert!(!dir.path().join("ran").exists(), "{line}");
    }
    let out = sh_recorded("resume 1 | cat\necho $?\n");
    assert_eq!(out.stdout, "2\n");
    assert_eq!(out.stderr, "pitot: resume: no pipeline has been recorded\n");
}

// Incomplete captures.

#[test]
fn a_limit_keeps_a_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_in(
        dir.path(),
        "flight limit 1K\nflight limit\nseq 1000 > all\n\
         cat all | cat | cat > through\npeek 1 > kept\necho $?\n\
         resume 1 | touch ran\necho $?\n\
         resume --partial 1 | cat | cat > resumed\nflight\n",
    );
    let read = |name: &str| std::fs::read(dir.path().join(name)).unwrap();
    let all = read("all");
    assert!(read("through") == all); // the live stages lose nothing
    assert!(read("kept") == all[..1024]);
    assert!(read("resumed") == all[..1024]);
    assert!(!dir.path().join("ran").exists());
    assert!(
        out.stdout.starts_with("1.0 KiB per link\n1\n2\n #"),
        "{}",
        out.stdout
    );
    assert_eq!(
        out.stderr,
        "pitot: peek: incomplete: kept the first 1.0 KiB of 3.8 KiB\n\
         pitot: resume: incomplete: kept the first 1.0 KiB of 3.8 KiB\n\
         pitot: use `resume --partial 1 | ...` to continue with what was kept\n"
    );
    let r = report(&out.stdout);
    assert_eq!(r.rows[1].input, "1.0 KiB");
    r.assert_note("peek 2 is incomplete: stage 1's output was incomplete");
}

/// Everywhere but in the foreground, the pipeline is started by a copy of the
/// shell, which must still find the recording.
#[test]
fn resume_in_a_subshell() {
    for (line, want) in [
        ("resume 1 | tail -1 && echo ok &\nwait", "3\nok\n"),
        ("! resume 1 | tail -1 &\nwait", "3\n"),
        ("resume 1 | tail -1 && resume 1 | head -1 &\nwait", "3\n1\n"),
        ("eval 'resume 1 | tail -1' | cat", "3\n"),
        ("resume --partial 1 | tail -1 && echo ok &\nwait", "3\nok\n"),
    ] {
        let out = sh_recorded(&format!("seq 3 | cat >/dev/null\n{line}\n"));
        assert_eq!((&*out.stdout, &*out.stderr), (want, ""), "{line}");
    }
}

/// The shell cannot see this `resume` before it starts the pipeline.
#[test]
fn a_hidden_resume_refuses_incomplete_data_too() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("s"), "resume 1\n").unwrap();
    for hidden in ["eval 'resume 1'", ". ./s"] {
        let script = format!("flight limit 1K\nseq 1000 | tail -1\n{hidden} | cat\n");
        let out = run_in(dir.path(), &script);
        assert_eq!(out.stdout, "1000\n", "{hidden}");
        assert!(
            out.stderr.contains("resume: incomplete: kept"),
            "{}",
            out.stderr
        );
        let out = run_in(dir.path(), &format!("seq 3 | cat >f\n{hidden} | cat\n"));
        assert_eq!((&*out.stdout, &*out.stderr), ("1\n2\n3\n", ""), "{hidden}");
    }
}

#[test]
fn exactly_the_limit_is_complete() {
    let out = sh_recorded("flight limit 6\nseq 3 | cat\npeek 1\nresume 1 | tail -1\n");
    assert_eq!(out.stdout, "1\n2\n3\n1\n2\n3\n3\n");
    assert_eq!(out.stderr, "");
}

#[test]
fn a_limit_of_zero_keeps_only_the_numbers() {
    let out = sh_recorded(
        "flight limit 0\nseq 3 | cat | tail -1\npeek 1\necho $?\nresume 2 | cat\necho $?\nflight\n",
    );
    assert!(out.stdout.starts_with("3\n1\n2\n #"), "{}", out.stdout);
    let r = report(&out.stdout);
    assert_eq!(
        r.facts(),
        [
            ["0", "-", "6 B", "seq 3"],
            ["0", "6 B", "6 B", "cat"],
            ["0", "6 B", "-", "tail -1"],
        ]
    );
    r.assert_note("peek 1 is incomplete: kept the first 0 B of 6 B");
}

#[test]
fn an_endless_writer_ends_with_its_reader() {
    let out =
        sh_recorded("yes | head -1 | cat\necho $?\nflight\npeek 2\nresume 1 | cat\necho $?\n");
    assert!(out.stdout.starts_with("y\n0\n #"), "{}", out.stdout);
    assert!(out.stdout.ends_with("\ny\n2\n"), "{}", out.stdout);
    let r = report(&out.stdout);
    assert_eq!(r.rows[0].exit, "SIGPIPE");
    assert_eq!(r.rows[1].exit, "0");
    r.assert_note("peek 1 is incomplete: stage 2 stopped reading");
    // Neither the signal nor the short input is a failure.
    assert!(!r.notes.contains("exited with"), "{r:#?}");
    assert!(!r.notes.contains("peek 2"), "{r:#?}");
    // The end travels up through several stages, and reaches a blocked writer.
    let r = flight("yes | cat | cat | sleep 0.3");
    let exits: Vec<_> = r.rows.iter().map(|r| &*r.exit).collect();
    assert_eq!(exits, ["SIGPIPE", "SIGPIPE", "SIGPIPE", "0"]);
}

/// The writer finishes and exits with 0 while its data waits in the relay, and
/// then the reader leaves. Everything was written, and everything was kept.
/// (Only Linux pipes are sure to be large enough to let this writer finish.)
#[cfg(target_os = "linux")]
#[test]
fn a_writer_that_finished_is_complete_even_if_its_reader_left() {
    let out = sh_recorded(
        "head -c 100000 /dev/zero | sleep 1\nresume 1 | wc -c\nresume --partial 1 | wc -c\n",
    );
    assert_eq!(out.stderr, "");
    assert_eq!(out.stdout, "100000\n100000\n");
}

/// Stage 2 reads the start of data that is still being written.
#[test]
fn resuming_from_a_running_stage_marks_later_stages_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let mut sh = Live::start(dir.path());
    sh.run("mkfifo go");
    sh.run("sh -c 'echo x; read l < go; echo y' | cat > /dev/null &");
    eventually("the first line is recorded", || sh.run("peek 1").0 == "x\n");
    assert_eq!(sh.run("resume 1 | cat"), (String::new(), 2));
    assert_eq!(sh.run("resume --partial 1 | cat | cat").0, "x\n");
    sh.run("echo > go");
    sh.run("wait");
    assert_eq!(sh.run("peek 2"), ("x\n".into(), 1));
}

// The relay must not change how a pipeline behaves.

/// Stage 1 waits for stage 2's reaction to its first line.
#[test]
fn data_is_passed_on_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_in(
        dir.path(),
        "mkfifo f\n\
         sh -c 'echo ping; read r < f; echo got $r' | cat | sh -c 'read l; echo $l-pong > f; cat'\n",
    );
    assert_eq!(out.stdout, "got ping-pong\n");
}

#[test]
fn a_writer_without_a_reader_dies_as_in_sh() {
    for script in [
        // Idle when the reader exits: the next write must fail.
        "sh -c 'trap \"\" TERM; sleep 1; echo x; echo survived >&2' | true\necho $?\n",
        "sh -c 'trap \"\" PIPE; sleep 1; echo x 2> /dev/null || echo failed >&2' | true\necho $?\n",
    ] {
        let mut sh = Command::new("/bin/sh");
        sh.env_remove("ENV");
        let want = run_command(sh, script.as_bytes());
        let got = sh_recorded(script);
        assert_eq!((got.stdout, got.stderr), (want.stdout, want.stderr));
    }
}

/// Leftover processes hold both ends of the pipe long after the stages exit.
#[test]
fn a_leftover_grandchild_does_not_hang_the_shell() {
    let start = Instant::now();
    let out = sh_recorded(
        "sh -c 'sleep 15 2> /dev/null & echo x' | head -1\n\
         sh -c 'sleep 15 2> /dev/null & echo x' | sh -c 'exec 3<&0; sleep 15 > /dev/null 2>&1 & head -1'\n\
         flight\npeek 1\nseq 3 | tail -1\n",
    );
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(out.stdout.starts_with("x\nx\n #"), "{}", out.stdout);
    assert!(out.stdout.ends_with("\nx\n3\n"), "{}", out.stdout);
}

#[test]
fn a_huge_stream_does_not_fill_memory() {
    let dir = tempfile::tempdir().unwrap();
    let mut sh = Live::start(dir.path());
    sh.run("flight limit 1M");
    sh.run("cat /dev/zero | cat > /dev/null &");
    eventually("500 MiB have passed", || {
        mib(&report(&sh.run("flight").0).rows[1].input) >= 500.0
    });
    let relays = sh.relays();
    assert_eq!(relays.len(), 1);
    assert!(relays[0].rss_kib < 50 << 10, "{} KiB", relays[0].rss_kib);
    let shell = std::process::id();
    let shell = processes()
        .into_iter()
        .find(|p| p.parent == shell && p.id == sh.child.id());
    assert!(shell.unwrap().rss_kib < 50 << 10);
    assert_eq!(sh.run("peek 1 | wc -c").0.trim(), "1048576");
}

#[test]
fn no_process_is_left_after_a_pipeline() {
    let dir = tempfile::tempdir().unwrap();
    let mut sh = Live::start(dir.path());
    for _ in 0..5 {
        assert_eq!(sh.run("seq 3 | cat | tail -1").0, "3\n");
    }
    eventually("the relay is gone", || sh.relays().is_empty());
    eventually("all children are reaped", || {
        sh.run(":");
        sh.children().is_empty()
    });
}

#[test]
fn a_killed_relay_does_not_hang_the_shell() {
    let dir = tempfile::tempdir().unwrap();
    let mut sh = Live::start(dir.path());
    sh.send("yes | cat | cat > /dev/null");
    eventually("the relay runs", || sh.relays().len() == 1);
    let pid = sh.relays()[0].id.cast_signed();
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    sh.finish();
    let r = report(&sh.run("flight").0);
    assert_eq!(r.rows[0].exit, "SIGPIPE");
    r.assert_note("peek 1 is incomplete: the recording was interrupted");
    assert_eq!(sh.run("resume 1 | cat"), (String::new(), 2));
    assert_eq!(sh.run("seq 3 | tail -1"), ("3\n".into(), 0));
    assert_eq!(sh.run("peek 1"), ("1\n2\n3\n".into(), 0));
}

#[test]
fn a_background_pipeline_can_be_watched() {
    let dir = tempfile::tempdir().unwrap();
    let mut sh = Live::start(dir.path());
    sh.run("mkfifo go");
    sh.run("sh -c 'echo x; read l < go; echo y; exit 4' | cat > out &");
    eventually("the first line is recorded", || {
        sh.run("peek 1") == ("x\n".into(), 1)
    });
    let r = report(&sh.run("flight").0);
    assert_eq!((&*r.rows[0].exit, &*r.rows[0].output), ("running", "2 B"));
    assert_eq!((&*r.rows[1].exit, &*r.rows[1].input), ("running", "2 B"));
    r.assert_note("peek 1 is incomplete: the pipeline is still running");
    sh.run("echo > go");
    assert_eq!(sh.run("wait").1, 0);
    let r = report(&sh.run("flight").0);
    assert_eq!((&*r.rows[0].exit, &*r.rows[0].output), ("4", "4 B"));
    assert_eq!((&*r.rows[1].exit, &*r.rows[1].output), ("0", "4 B"));
    assert_eq!(sh.run("peek 1"), ("x\ny\n".into(), 0));
}

// Descriptors and files.

#[cfg(target_os = "linux")]
#[test]
fn children_do_not_inherit_captures() {
    let list = "ls -l /proc/self/fd | sed 's/.* \\([0-9]* -> .*\\)/\\1/' | cat";
    let out = sh_recorded(&format!(
        "flight off\n{list}\necho ==\nflight on\nseq 3 | cat | tail -1\necho ==\n{list}\necho ==\npeek 1 | {list}\n"
    ));
    let parts: Vec<_> = out.stdout.split("==\n").collect();
    let numbers = |part: &str| -> Vec<String> {
        let number = |l: &str| Some(l.split_once(" -> ")?.0.to_string());
        part.lines().filter_map(number).collect()
    };
    let plain = numbers(parts[0]);
    assert!(plain.len() >= 4, "{}", out.stdout);
    assert_eq!(numbers(parts[2]), plain);
    assert_eq!(numbers(parts[3]), plain);
    assert!(!out.stdout.contains("memfd"), "{}", out.stdout);
}

#[test]
fn no_files_are_left_in_tmpdir() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_in(
        dir.path(),
        "seq 3 | cat | sh -c 'cat; ls -a \"$TMPDIR\"'\npeek 1\nls -a $TMPDIR\n",
    );
    assert_eq!(out.stdout, "1\n2\n3\n.\n..\n1\n2\n3\n.\n..\n");
}

// Settings.

/// Not an older pipeline in place of the one that was asked about.
#[test]
fn a_subshell_says_that_it_does_not_record() {
    let out = sh_recorded("seq 3 | tail -1\neval 'seq 9 | wc -l >/dev/null; peek 1' | cat\n");
    assert_eq!(out.stdout, "3\n");
    let message = "no pipeline has been recorded (pipelines in a subshell are not recorded)\n";
    assert!(out.stderr.ends_with(message), "{}", out.stderr);
    // Not even after `resume`, which leaves the recording for the next one.
    let out = sh_recorded("seq 3 | tail -1\neval 'resume 1 | tail -1; peek 1' | cat\n");
    assert_eq!(out.stdout, "3\n3\n");
    assert!(out.stderr.ends_with(message), "{}", out.stderr);
}

#[test]
fn a_report_in_a_pipeline_knows_that_the_recorder_is_on() {
    let out = sh_recorded("flight | cat\nseq 3 | tail -1\nflight | cat\n");
    assert_eq!(out.stderr, "pitot: flight: no pipeline has been recorded\n");
    assert!(
        !out.stdout.contains("the recorder is off"),
        "{}",
        out.stdout
    );
}

#[test]
fn the_recorder_can_be_switched_off_on_and_cleared() {
    let out = run_with(
        None,
        "seq 1 | cat\nflight\necho $?\nflight on\nseq 2 | tail -1\nflight off\nseq 3 | tail -1\n\
         flight | grep -c '^ 1 .*seq 2'\nresume 1 | head -1\nflight clear\nflight\necho $?\npeek 1\necho $?\n",
    );
    assert_eq!(out.stdout, "1\n1\n2\n3\n1\n1\n1\n1\n");
    let peek = NOTHING_RECORDED.replace("flight: no", "peek: no");
    assert_eq!(
        out.stderr,
        format!("{NOTHING_RECORDED}{NOTHING_RECORDED}{peek}")
    );
}

#[test]
fn bad_settings_are_refused() {
    let out = sh_recorded(
        "flight limit 2M\nflight limit junk\necho $?\nflight limit -1\necho $?\nflight limit\n\
         flight bogus\necho $?\nflight on off\necho $?\n",
    );
    assert_eq!(out.stdout, "1\n1\n2.0 MiB per link\n2\n2\n");
    let usage = "pitot: usage: flight [on | off | clear | limit [SIZE]]\n";
    let size = |s| format!("pitot: flight: {s}: not a size (try 64M)\n");
    assert_eq!(out.stderr, size("junk") + &size("-1") + usage + usage);
}

#[test]
fn the_environment_sets_the_recorder_up() {
    let script = "flight limit\nseq 3 | tail -1\nflight | grep -c '^ 1 .*seq'\n";
    let default = "64.0 MiB per link\n3\n";
    for (value, stdout, stderr) in [
        (Some("on"), format!("{default}1\n"), ""),
        (Some("off"), format!("{default}0\n"), NOTHING_RECORDED),
        (None, format!("{default}0\n"), NOTHING_RECORDED),
    ] {
        let out = run_with(value, script);
        assert_eq!((out.stdout, &*out.stderr), (stdout, stderr), "{value:?}");
    }
    let out = run_with(
        Some("1K"),
        "flight limit\nflight on\nseq 1000 | tail -1\npeek 1 | wc -c\n",
    );
    let words: Vec<_> = out.stdout.split_whitespace().collect();
    assert_eq!(words, ["1.0", "KiB", "per", "link", "1000", "1024"]);
    let out = run_with(Some("garbage"), "flight limit\necho ok\n");
    assert_eq!(out.stdout, "64.0 MiB per link\nok\n");
    let warning = "pitot: PITOT_FLIGHT: expected on, off or a size such as 64M\n";
    assert_eq!(out.stderr, warning);
}

#[test]
fn an_interactive_shell_records_unless_the_line_starts_with_a_space() {
    let mut p = Pty::start();
    p.run("seq 3 | grep 2");
    p.run(" seq 9 | grep 8");
    let r = report(&p.run("flight"));
    assert_eq!(r.rows[0].command, "seq 3");
    assert_eq!(r.rows[1].command, "grep 2");
}

/// The relay writes captures to a file, so the file size limit applies to it.
/// Going over it must cost only the capture and never the pipeline's data.
#[test]
fn a_file_size_limit_does_not_cut_the_pipeline_short() {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -f 1; exec \"$0\""]).arg(shell());
    cmd.env("PITOT_FLIGHT", "on");
    let script = "seq 100000 | tail -1\npeek 1 | tail -c 1 >/dev/null\nresume 1 | cat\necho $?\n";
    let out = run_command(cmd, script.as_bytes());
    assert_eq!(out.stdout, "100000\n2\n", "{}", out.stderr);
    assert!(out.stderr.contains("resume: incomplete: kept the first"));
}

/// Even the recorder's counters do not fit in no bytes at all.
#[test]
fn a_file_size_limit_of_zero_does_not_kill_the_shell() {
    let dir = tempfile::tempdir().unwrap();
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "ulimit -f 0; exec \"$0\""]).arg(shell());
    cmd.env("PITOT_FLIGHT", "on").current_dir(dir.path());
    let script = "seq 100000 | tail -1\necho a >f\necho $?\nhead -c 9 /dev/zero >f\necho $?\n";
    let out = run_command(cmd, script.as_bytes());
    // Other programs still get the signal, as they would without the shell.
    let killed = 128 + libc::SIGXFSZ;
    assert_eq!(
        out.stdout,
        format!("100000\n1\n{killed}\n"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("not recording"), "{}", out.stderr);

    // Whoever starts the shell may have the signal ignored.
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "trap '' XFSZ; ulimit -f 0; exec \"$0\""])
        .arg(shell());
    cmd.current_dir(dir.path());
    let script = "head -c 9 /dev/zero >f 2>/dev/null\necho $?\n";
    assert_eq!(run_command(cmd, script.as_bytes()).stdout, "1\n");
}

/// When a relay dies its readers see an ordinary end-of-file, and exit with 0.
#[test]
fn a_pipeline_whose_relay_was_killed_fails() {
    let dir = tempfile::tempdir().unwrap();
    // The relay is the shell's child that leads a process group of its own.
    let script = "echo x\n\
        ps -A -o pid= -o ppid= -o pgid= |\n\
        awk -v shell=$PPID '$2 == shell && $1 == $3 { print $1 }' | xargs kill -9\n\
        sleep 1\n";
    std::fs::write(dir.path().join("kill-relay"), script).unwrap();
    let out = run_in(dir.path(), "sh kill-relay | cat\necho $?\n");
    assert_eq!(out.stdout, "x\n1\n", "{}", out.stderr);
    assert!(
        out.stderr.contains("the recorder was killed"),
        "{}",
        out.stderr
    );
}

/// Its output is just as incomplete, and nobody waits for its status.
#[test]
fn a_background_job_whose_relay_was_killed_is_reported() {
    let mut p = Pty::start();
    p.line("sleep 30 | cat > out &");
    p.expect("$ ");
    let relay = |p: &Pty| {
        p.children()
            .into_iter()
            .find(|c| c.command.starts_with(shell().to_str().unwrap()))
    };
    eventually("the relay runs", || {
        relay(&p).is_some_and(|r| r.pid == r.pgid)
    });
    let pid = relay(&p).unwrap().pid;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    p.line("kill %1");
    let mut out = String::new();
    eventually("the report", || {
        out += &p.enter();
        out.contains("the recorder was killed")
    });
}

/// The kill is only known once the shell has collected the process, and the
/// shell may not have had a reason to do that yet.
#[test]
fn a_writer_killed_in_the_background_is_not_complete() {
    let out = sh_recorded(
        "sh -c 'seq 5; kill -9 $$' | cat >/dev/null & sleep 0.5; peek 1; echo $?; resume 1 | cat; echo $?\n",
    );
    assert_eq!(out.stdout, "1\n2\n3\n4\n5\n1\n2\n", "{}", out.stderr);
    assert!(out.stderr.contains("killed by SIGKILL"), "{}", out.stderr);
}

#[test]
fn a_resume_that_could_not_pass_its_data_on_is_not_complete() {
    let out = sh_recorded(
        "seq 5 | cat >/dev/null\nresume 1 >/nonexistent/x | cat | cat\npeek 2\necho $?\n\
         resume 2 | wc -c\necho $?\n",
    );
    assert_eq!(out.stdout, "1\n2\n", "{}", out.stderr);
}

/// `3>&1` here is the outer pipe. The stages close their copies, so the outer
/// `cat` can only be kept waiting by the relay.
#[test]
fn the_relay_does_not_hold_inherited_descriptors() {
    let mut cmd = Command::new("sh");
    let script = "\"$0\" -c 'sleep 8 3>&- | sleep 8 3>&- &' 3>&1 >/dev/null 2>&1 | cat";
    cmd.args(["-c", script]).arg(shell());
    cmd.env("PITOT_FLIGHT", "on");
    let start = Instant::now();
    run_command(cmd, b"");
    assert!(start.elapsed() < Duration::from_secs(5));
}
