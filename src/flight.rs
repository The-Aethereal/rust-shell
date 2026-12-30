//! The flight recorder's data: what is known about the last pipeline, and how
//! it is reported. The bytes themselves are gathered by `relay`.

use crate::jobs::{Proc, State, signal_name};
use crate::relay::{LinkStats, Relay, Stats};
use std::cell::RefCell;
use std::fmt::Write;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

pub const DEFAULT_LIMIT: u64 = 64 << 20;

/// Below this wall time, process start-up dominates and naming a bottleneck
/// would be noise.
const MIN_RANKED: Duration = Duration::from_millis(20);

#[derive(Clone)]
pub struct Flight {
    pub enabled: bool,
    /// Bytes to keep per link. With 0, only the numbers are recorded.
    pub limit: u64,
    pub last: Option<Rc<RefCell<Recording>>>,
    /// A later pipeline was not recorded because it ran in a subshell.
    pub skipped: bool,
}

/// Why a capture is not the full output of the stage that wrote it.
#[derive(Debug, Clone, PartialEq)]
pub enum Flaw {
    /// Nothing is known to be complete until the whole pipeline has ended.
    Running,
    /// The stages ended, but a process they left behind holds a pipe open.
    LeftOpen,
    Truncated,
    /// The next stage stopped reading while the output was still open.
    ReaderLeft,
    WriterKilled(i32),
    /// The relay process was killed.
    Lost,
    /// The stage itself worked on incomplete input. Holds the stage number at
    /// which data went missing.
    Upstream(usize),
}

/// The bytes a stage wrote to the next one.
#[derive(Debug, Clone)]
pub struct Capture {
    pub file: Rc<File>,
    pub kept: u64,
    pub total: u64,
    pub flaw: Option<Flaw>,
}

impl Capture {
    /// Explains what is missing from the capture of stage `n`'s output.
    pub fn explain(&self, n: usize) -> Option<String> {
        let kept = format!("kept the first {}", bytes(self.kept));
        Some(match self.flaw.as_ref()? {
            Flaw::Running => format!("the pipeline is still running; {kept} so far"),
            Flaw::LeftOpen => format!("a leftover process still has a pipe open; {kept} so far"),
            Flaw::Truncated => format!("{kept} of {}", bytes(self.total)),
            Flaw::ReaderLeft => format!(
                "stage {} stopped reading before stage {n} finished writing; {kept}",
                n + 1
            ),
            Flaw::WriterKilled(sig) => {
                format!("stage {n} was killed by {}; {kept}", signal_name(*sig))
            }
            Flaw::Lost => format!("the recording was interrupted; {kept}"),
            Flaw::Upstream(k) => format!("stage {k}'s output was incomplete; {kept}"),
        })
    }
}

/// Everything known about one stage at one moment.
#[derive(Debug, Clone)]
pub struct Stage {
    pub text: String,
    pub state: State,
    pub wall: Duration,
    /// `wall` is an upper bound (see `Proc::found_late`).
    pub wall_is_bound: bool,
    pub cpu: Duration,
    pub busy: Duration,
    pub bytes_in: Option<u64>,
    pub bytes_out: Option<u64>,
    /// What it wrote to the next stage. `None` for the last stage.
    pub capture: Option<Capture>,
    /// Carried over from an earlier run by `resume`.
    pub reused: bool,
}

/// The file that the last stage's standard output is redirected to.
pub struct OutputFile {
    path: PathBuf,
    append: bool,
    before: Option<(u64, SystemTime)>,
}

impl OutputFile {
    pub fn new(path: PathBuf, append: bool) -> OutputFile {
        let before = size_and_time(&path);
        OutputFile {
            path,
            append,
            before,
        }
    }

    /// How much was written, or `None` if the file was never touched, for
    /// example because another redirection failed first.
    fn written(&self) -> Option<u64> {
        let now = size_and_time(&self.path)?;
        let old = self.before.filter(|_| self.append).map_or(0, |b| b.0);
        (self.before != Some(now)).then(|| now.0.saturating_sub(old))
    }
}

/// Regular files only: a device such as /dev/null has no meaningful size.
fn size_and_time(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    Some((meta.len(), meta.modified().ok()?))
}

pub struct Recording {
    epoch: Instant,
    /// Stages taken over from the previous recording by `resume`.
    base: Vec<Stage>,
    texts: Vec<String>,
    procs: Vec<Proc>,
    relay: Relay,
    output: Option<OutputFile>,
    output_size: Option<u64>,
}

impl Recording {
    /// `texts` and `procs` describe the processes the relay is connected to.
    /// When `base` is not empty, the first of them is the `resume` process,
    /// which stands in for the last stage of `base`.
    pub fn new(
        epoch: Instant,
        base: Vec<Stage>,
        texts: Vec<String>,
        procs: Vec<Proc>,
        relay: Relay,
        output: Option<OutputFile>,
    ) -> Recording {
        Recording {
            epoch,
            base,
            texts,
            procs,
            relay,
            output,
            output_size: None,
        }
    }

    /// Called by the job table whenever a process changes state.
    pub fn update(&mut self, index: usize, proc: &Proc) {
        self.procs[index] = proc.clone();
        if index + 1 == self.procs.len()
            && proc.state.is_done()
            && let Some(out) = &self.output
        {
            self.output_size = out.written();
        }
    }

    pub fn stages(&self) -> std::io::Result<Vec<Stage>> {
        let finished = self.finished();
        let settled = self.relay.settle(if finished { 500 } else { 0 });
        let stats = self.relay.stats()?;
        let mut stages = self.base.clone();
        for index in usize::from(!stages.is_empty())..self.procs.len() {
            stages.push(self.stage(index, &stats, settled));
        }
        // After `resume`, the first process only fed the kept data to the first
        // new stage. If it failed, that stage worked on less than it should.
        let fed = self.base.last().and_then(|s| s.capture.as_ref());
        let fed = fed.is_none_or(|kept| {
            let link = stats.links[0];
            link.reader_gone || (link.eof && link.produced == kept.kept)
        });
        mark_upstream_flaws(&mut stages, fed);
        Ok(stages)
    }

    fn finished(&self) -> bool {
        self.procs.iter().all(|p| p.state.is_done())
    }

    pub fn relay_ended(&self, timeout_ms: u16) -> bool {
        self.relay.settle(timeout_ms)
    }

    pub fn set_paused(&self, paused: bool) {
        self.relay.set_paused(paused);
    }

    fn stage(&self, i: usize, stats: &Stats, settled: bool) -> Stage {
        let proc = &self.procs[i];
        let input = i.checked_sub(1).map(|i| stats.links[i]);
        let output = stats.links.get(i);
        let mut busy = stats.busy[i];
        // The relay counts a stage as busy from when it closes its pipes until
        // the relay itself ends. Replace that with the time until its exit,
        // which can be before or after the end of the relay.
        if let Some(end) = proc.ended().filter(|_| !proc.found_late) {
            busy = (busy + (end - self.epoch)).saturating_sub(stats.elapsed);
        }
        // A stage that takes all its input and then computes looks starved from
        // outside. Its CPU time shows that it was not.
        busy = busy.max(proc.cpu);
        Stage {
            text: self.texts[i].replace('\n', " "), // one table row each
            state: proc.state,
            wall: proc.wall(),
            wall_is_bound: proc.found_late,
            cpu: proc.cpu,
            busy: busy.min(proc.wall()),
            bytes_in: input.map(|l| l.delivered),
            bytes_out: output.map_or(self.output_size, |l| Some(l.produced)),
            capture: output.map(|link| Capture {
                file: self.relay.captures[i].clone(),
                kept: link.kept,
                total: link.produced,
                flaw: flaw(link, proc.state, settled, self.finished()),
            }),
            reused: false,
        }
    }
}

fn flaw(link: &LinkStats, writer: State, settled: bool, finished: bool) -> Option<Flaw> {
    if !settled || !writer.is_done() {
        Some(if finished {
            Flaw::LeftOpen
        } else {
            Flaw::Running
        })
    } else if link.reader_gone {
        Some(Flaw::ReaderLeft)
    } else if !link.eof {
        Some(Flaw::Lost)
    } else if let State::Killed(sig) = writer {
        Some(Flaw::WriterKilled(sig))
    } else if link.kept < link.produced {
        Some(Flaw::Truncated)
    } else {
        None
    }
}

/// A stage that read incomplete data produced incomplete results, however
/// cleanly it exited. A reader that chose to stop early is different: `head`
/// has everything it wanted. `fed` is false if `resume` did not manage to pass
/// on all that was kept.
fn mark_upstream_flaws(stages: &mut [Stage], fed: bool) {
    let mut broken = None;
    for i in 0..stages.len() {
        let next_is_new = stages.get(i + 1).is_some_and(|s| !s.reused);
        let resumed_here = stages[i].reused && next_is_new;
        let Some(capture) = &mut stages[i].capture else {
            continue;
        };
        if let (None, Some(k)) = (&capture.flaw, broken) {
            capture.flaw = Some(Flaw::Upstream(k));
        }
        let harms_next = match &capture.flaw {
            Some(Flaw::WriterKilled(_) | Flaw::Lost | Flaw::Upstream(_)) => true,
            // The live reader got all the bytes. Only a resumed one did not.
            Some(Flaw::Truncated | Flaw::ReaderLeft | Flaw::Running | Flaw::LeftOpen) => {
                resumed_here
            }
            None => false,
        };
        if harms_next || (resumed_here && !fed) {
            broken = broken.or(Some(i + 1));
        }
    }
}

pub fn report(stages: &[Stage]) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        " #  {:<9} {:>8} {:>8} {:>8} {:>10} {:>10}  command",
        "exit", "wall", "cpu", "busy", "in", "out"
    );
    for (i, s) in stages.iter().enumerate() {
        let exit = match s.state {
            State::Running => "running".into(),
            State::Stopped(_) => "stopped".into(),
            State::Exited(code) => code.to_string(),
            State::Killed(sig) => signal_name(sig),
        };
        let bound = if s.wall_is_bound { "<" } else { "" };
        let size = |b: Option<u64>| b.map_or_else(|| "-".into(), bytes);
        let _ = writeln!(
            out,
            "{:>2}  {:<9} {:>8} {:>8} {:>8} {:>10} {:>10}  {}{}",
            i + 1,
            exit,
            format!("{bound}{}", time(s.wall)),
            time(s.cpu),
            time(s.busy),
            size(s.bytes_in),
            size(s.bytes_out),
            s.text,
            if s.reused { "  (reused)" } else { "" },
        );
    }
    out.push_str(&findings(stages));
    out
}

/// The lines under the table that say where to look.
fn findings(stages: &[Stage]) -> String {
    let mut out = String::new();
    let live = || stages.iter().enumerate().filter(|(_, s)| !s.reused);
    let longest = live().map(|(_, s)| s.wall).max().unwrap_or_default();
    let slowest = live().max_by_key(|(_, s)| s.busy);
    if let Some((i, s)) = slowest.filter(|_| longest >= MIN_RANKED) {
        let close = live().filter(|(j, o)| *j != i && o.busy * 10 >= s.busy * 9);
        let close: Vec<String> = close.map(|(j, _)| (j + 1).to_string()).collect();
        let _ = writeln!(
            out,
            "bottleneck: stage {} (`{}`), busy for {} of {}{}",
            i + 1,
            s.text,
            time(s.busy),
            time(longest),
            if close.is_empty() {
                String::new()
            } else {
                format!("; about as busy: stage {}", close.join(", "))
            }
        );
    }
    let empty = |s: &Stage| {
        let end = s.capture.as_ref().filter(|c| c.total == 0);
        s.state.is_done() && end.is_some_and(|c| c.flaw != Some(Flaw::ReaderLeft))
    };
    if let Some(i) = stages.iter().position(empty) {
        let text = &stages[i].text;
        let _ = writeln!(out, "first to pass nothing on: stage {} (`{text}`)", i + 1);
    }
    for (i, s) in stages.iter().enumerate() {
        let n = i + 1;
        let end = match s.state {
            State::Exited(code) if code != 0 => format!("exited with {code}"),
            // SIGPIPE is the normal end of a writer whose reader has finished.
            State::Killed(sig) if sig != libc::SIGPIPE => {
                format!("was killed by {}", signal_name(sig))
            }
            _ => String::new(),
        };
        if !end.is_empty() {
            let _ = writeln!(out, "stage {n} (`{}`) {end}", s.text);
        }
        let Some(capture) = &s.capture else { continue };
        if let Some(why) = capture.explain(n) {
            let _ = writeln!(out, "peek {n} is incomplete: {why}");
        }
    }
    out
}

/// Formats a byte count, exactly when it is small.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    #[allow(clippy::cast_precision_loss)] // shown to one decimal place
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1023.95 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

fn time(d: Duration) -> String {
    if d < Duration::from_secs(1) {
        format!("{}ms", d.as_millis())
    } else if d < Duration::from_secs(100) {
        format!("{:.2}s", d.as_secs_f64())
    } else {
        format!("{}s", d.as_secs())
    }
}

/// Parses `4096`, `64K`, `64M` or `2G`.
pub fn parse_size(s: &str) -> Option<u64> {
    let (digits, shift) = match s.char_indices().last()? {
        (i, 'K' | 'k') => (&s[..i], 10),
        (i, 'M' | 'm') => (&s[..i], 20),
        (i, 'G' | 'g') => (&s[..i], 30),
        _ => (s, 0),
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(flaw: Option<Flaw>, reused: bool) -> Stage {
        Stage {
            text: "x".into(),
            state: State::Exited(0),
            wall: Duration::from_secs(1),
            wall_is_bound: false,
            cpu: Duration::ZERO,
            busy: Duration::ZERO,
            bytes_in: Some(5),
            bytes_out: Some(5),
            capture: Some(Capture {
                file: Rc::new(File::open("/dev/null").unwrap()),
                kept: 5,
                total: 5,
                flaw,
            }),
            reused,
        }
    }

    fn flaws(mut stages: Vec<Stage>) -> Vec<Option<Flaw>> {
        mark_upstream_flaws(&mut stages, true);
        stages
            .into_iter()
            .map(|s| s.capture.unwrap().flaw)
            .collect()
    }

    #[test]
    fn a_killed_stage_taints_everything_after_it() {
        let killed = Some(Flaw::WriterKilled(9));
        assert_eq!(
            flaws(vec![
                stage(None, false),
                stage(killed.clone(), false),
                stage(None, false),
                stage(None, false)
            ]),
            [
                None,
                killed,
                Some(Flaw::Upstream(2)),
                Some(Flaw::Upstream(2))
            ]
        );
    }

    #[test]
    fn truncation_only_matters_to_stages_that_read_the_capture() {
        let cut = Some(Flaw::Truncated);
        let live = flaws(vec![stage(cut.clone(), false), stage(None, false)]);
        assert_eq!(live, [cut.clone(), None]);
        let resumed = flaws(vec![stage(cut.clone(), true), stage(None, false)]);
        assert_eq!(resumed, [cut.clone(), Some(Flaw::Upstream(1))]);
        // Resuming after stage 2 uses stage 2's complete output.
        let later = flaws(vec![
            stage(cut.clone(), true),
            stage(None, true),
            stage(None, false),
        ]);
        assert_eq!(later, [cut, None, None]);
    }

    #[test]
    fn link_flaws() {
        let ok = LinkStats {
            produced: 9,
            delivered: 9,
            kept: 9,
            eof: true,
            reader_gone: false,
        };
        let done = State::Exited(0);
        assert_eq!(flaw(&ok, done, true, true), None);
        let short = LinkStats { kept: 3, ..ok };
        assert_eq!(flaw(&short, done, true, true), Some(Flaw::Truncated));
        let open = LinkStats { eof: false, ..ok };
        assert_eq!(flaw(&open, done, true, true), Some(Flaw::Lost));
        // Complete numbers are not trusted before everything has ended.
        let running = Some(Flaw::Running);
        assert_eq!(flaw(&ok, State::Running, true, false), running);
        assert_eq!(flaw(&ok, done, false, false), running);
        assert_eq!(flaw(&ok, done, false, true), Some(Flaw::LeftOpen));
        let left = LinkStats {
            eof: false,
            reader_gone: true,
            ..ok
        };
        assert_eq!(
            flaw(&left, State::Killed(13), true, true),
            Some(Flaw::ReaderLeft)
        );
        assert_eq!(
            flaw(&ok, State::Killed(9), true, true),
            Some(Flaw::WriterKilled(9))
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("64M"), Some(64 << 20));
        assert_eq!(parse_size("10"), Some(10));
        assert_eq!(parse_size("0"), Some(0));
        for bad in ["", "M", "-1", "1.5M", "99999999999G", "é"] {
            assert_eq!(parse_size(bad), None, "{bad}");
        }
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes((1 << 20) - 1), "1.0 MiB");
        assert_eq!(bytes(3 << 30), "3.0 GiB");
    }
}
