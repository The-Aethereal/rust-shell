//! The flight recorder's data: what is known about the last pipeline, and how
//! it is reported. The bytes themselves are gathered by `relay`.

use crate::jobs::{Proc, State, signal_name};
use crate::relay::{LinkStats, Relay, Stats};
use std::cell::RefCell;
use std::fmt::Write;
use std::fs::File;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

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
}

/// Why a capture is not the full output of the stage that wrote it.
#[derive(Debug, Clone, PartialEq)]
pub enum Flaw {
    Running,
    Truncated,
    /// The next stage stopped reading, so the writer was stopped early.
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
            Flaw::Running => format!("stage {n} is still running; {kept} so far"),
            Flaw::Truncated => format!("{kept} of {}", bytes(self.total)),
            Flaw::ReaderLeft => format!(
                "stage {} stopped reading, which ended stage {n} early; {kept}",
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

/// A regular file that the last stage writes to.
pub struct OutputFile {
    pub path: PathBuf,
    pub size_before: u64,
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
            self.output_size = std::fs::metadata(&out.path)
                .ok()
                .map(|m| m.len().saturating_sub(out.size_before));
        }
    }

    pub fn stages(&self) -> std::io::Result<Vec<Stage>> {
        let finished = self.procs.iter().all(|p| p.state.is_done());
        let settled = self.relay.settle(if finished { 500 } else { 0 });
        let stats = self.relay.stats()?;
        let mut stages = self.base.clone();
        for index in usize::from(!stages.is_empty())..self.procs.len() {
            stages.push(self.stage(index, &stats, settled));
        }
        mark_upstream_flaws(&mut stages);
        Ok(stages)
    }

    fn stage(&self, i: usize, stats: &Stats, settled: bool) -> Stage {
        let proc = &self.procs[i];
        let input = i.checked_sub(1).map(|i| stats.links[i]);
        let output = stats.links.get(i);
        let mut busy = stats.busy[i];
        if output.is_none() && settled {
            // The relay is gone once the last link closes. After that the last
            // stage was working alone until it exited.
            let end = proc.ended().unwrap_or_else(Instant::now);
            busy += (end - self.epoch).saturating_sub(stats.elapsed);
        }
        Stage {
            text: self.texts[i].clone(),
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
                flaw: flaw(link, proc.state, settled),
            }),
            reused: false,
        }
    }
}

fn flaw(link: &LinkStats, writer: State, settled: bool) -> Option<Flaw> {
    if link.reader_gone {
        Some(Flaw::ReaderLeft)
    } else if !link.eof {
        Some(if settled { Flaw::Lost } else { Flaw::Running })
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
/// has everything it wanted.
fn mark_upstream_flaws(stages: &mut [Stage]) {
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
            Some(Flaw::Truncated | Flaw::ReaderLeft) => resumed_here,
            Some(Flaw::Running) | None => false,
        };
        if harms_next {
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
        let _ = writeln!(
            out,
            "bottleneck: stage {} (`{}`), busy for {} of {}",
            i + 1,
            s.text,
            time(s.busy),
            time(longest)
        );
    }
    for (i, s) in stages.iter().enumerate() {
        let n = i + 1;
        let failed = match s.state {
            State::Exited(code) => code != 0,
            // SIGPIPE is the normal end of a writer whose reader has finished.
            State::Killed(sig) => sig != libc::SIGPIPE,
            _ => false,
        };
        if failed {
            let _ = writeln!(out, "stage {n} did not succeed (`{}`)", s.text);
        }
        let Some(capture) = &s.capture else { continue };
        if capture.total == 0 && s.state.is_done() && s.bytes_in != Some(0) {
            let _ = writeln!(out, "first empty output: stage {n} (`{}`)", s.text);
        }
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
        mark_upstream_flaws(&mut stages);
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
        assert_eq!(flaw(&ok, done, true), None);
        let short = LinkStats { kept: 3, ..ok };
        assert_eq!(flaw(&short, done, true), Some(Flaw::Truncated));
        let open = LinkStats { eof: false, ..ok };
        assert_eq!(flaw(&open, State::Running, false), Some(Flaw::Running));
        assert_eq!(flaw(&open, done, true), Some(Flaw::Lost));
        let left = LinkStats {
            eof: false,
            reader_gone: true,
            ..ok
        };
        assert_eq!(flaw(&left, State::Killed(13), true), Some(Flaw::ReaderLeft));
        assert_eq!(
            flaw(&ok, State::Killed(9), true),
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
