# pitot

[![CI](https://github.com/The-Aethereal/rust-shell/actions/workflows/ci.yml/badge.svg)](https://github.com/The-Aethereal/rust-shell/actions/workflows/ci.yml)

A Unix shell, written from scratch in Rust, with a **flight recorder for pipelines**.

When a pipeline prints the wrong thing, or nothing, a normal shell cannot say which stage is to blame. Finding out means running it again piece by piece, including the slow part. pitot already knows: it kept count of what went through every pipe, and a copy of the data.

Here the first stage takes two seconds and the result is empty:

```console
$ demo/fetch-logs | grep " 500 " | awk '{ print $3 }' | sort | uniq -c | sort -rn
$ flight
 #  exit          wall      cpu     busy         in        out  command
 1  0            2.19s    192ms    2.19s          -    6.9 MiB  demo/fetch-logs
 2  1            2.19s     13ms    184ms    6.9 MiB        0 B  grep " 500 "
 3  0            2.19s      1ms      1ms        0 B        0 B  awk '{ print $3 }'
 4  0            2.19s      1ms      1ms        0 B        0 B  sort
 5  0            2.19s      0ms      1ms        0 B        0 B  uniq -c
 6  0            2.19s      1ms      1ms        0 B          -  sort -rn
bottleneck: stage 1 (`demo/fetch-logs`), busy for 2.19s of 2.19s
first to pass nothing on: stage 2 (`grep " 500 "`)
stage 2 (`grep " 500 "`) exited with 1
```

`grep` received 6.9 MiB and passed nothing on. `peek 1` shows what stage 1 gave it, and `resume 1` continues from there with new stages, without running `fetch-logs` again:

```console
$ demo/fetch-logs | grep " 500 " | wc -l
0
$ peek 1 | head -2
10:00:00 GET /health status=200 46ms
10:00:00 GET /login status=200 14ms
$ resume 1 | grep "status=500" | awk '{ print $3 }' | sort | uniq -c | sort -rn
   1449 /cart
   1422 /login
    712 /search
    712 /checkout
    711 /health
```

The commands are ordinary programs and need no wrapper or preparation. Tools such as [pipespy](https://github.com/junyu-w/pipespy) and [tapper](https://github.com/JoaquinCampo/tapper) offer similar views for a pipeline that you hand them as a string. A shell already owns the processes and the pipes, so here it works afterwards, on whatever you just ran.

## What it is for, and what it is not

Use pitot **next to your usual shell**: start it when you build or debug a pipeline, and leave it with `exit` or Ctrl-D. It is young, and it is **not a replacement for bash or zsh, and not a login shell**.

It has pipelines, redirections, variables, globbing, job control, history and completion. It does not have:

- `if`, loops, functions, `$(...)`, arithmetic or here-documents
- aliases, `set`, `read`, `trap`, `exec` and some other builtins
- a startup file or a custom prompt: `PS1` has no effect

When you use something from the first two lines, pitot says so and does not run the line. Scripts for bash or sh are best left to bash and sh: `sh script.sh` works in pitot like any other command. The full list is under [known limits](#known-limits).

## At a glance

| | | Where to check |
|---|---|---|
| **Behaves like `sh`** | 381 scripts give the same output, exit status and files as dash, with the recorder off and on | [`compare_sh.rs`](tests/compare_sh.rs) |
| **Tested where it is hard** | 50 tests drive the shell on a real pseudo-terminal: Ctrl-C, Ctrl-Z, terminal handoff, raw mode, zombies | [`interactive.rs`](tests/interactive.rs) |
| **Honest about its data** | 52 tests for the recorder, several of which try to make it present partial data as complete | [`recorder.rs`](tests/recorder.rs) |
| **Small unsafe surface** | 10 `unsafe` blocks, all in one file, each with a written justification | [`sys.rs`](src/sys.rs) |
| **Measured** | Benchmarks against dash and bash, including the case where the recorder is 2.5 times slower | [Benchmarks](#benchmarks) |
| **Portable** | Every pull request and every push to `main` is tested on Linux and macOS | [CI](https://github.com/The-Aethereal/rust-shell/actions/workflows/ci.yml) |
| **Documentation that runs** | Each `$` example in this file is executed by a test and its output compared | [`readme.rs`](tests/readme.rs) |

It is about 4,000 lines of Rust without comments and tests. The only sizeable dependency is `rustyline`, for line editing. Process, signal and job control are the project's own code.

## Contents

- [What it is for, and what it is not](#what-it-is-for-and-what-it-is-not)
- [Install](#install)
- [A tour](#a-tour)
- [How it works](#how-it-works)
- [The flight recorder in depth](#the-flight-recorder-in-depth)
- [Hard problems and how they are solved](#hard-problems-and-how-they-are-solved)
- [Design decisions](#design-decisions)
- [Testing](#testing)
- [Benchmarks](#benchmarks)
- [Reference](#reference)
- [Known limits](#known-limits)
- [Origin](#origin)
- [License](#license)

## Install

On Linux, macOS or WSL, with [Rust](https://rustup.rs) 1.91 or newer:

```bash
cargo install --locked --git https://github.com/The-Aethereal/rust-shell
pitot
```

Or take a binary for Linux or macOS, which needs no Rust, from the [releases page](https://github.com/The-Aethereal/rust-shell/releases). `SHA256SUMS` there has the checksums:

```bash
target=x86_64-unknown-linux-musl   # or aarch64-unknown-linux-musl, aarch64-apple-darwin, x86_64-apple-darwin
curl -fLO "https://github.com/The-Aethereal/rust-shell/releases/latest/download/pitot-$target.tar.gz"
tar xzf "pitot-$target.tar.gz"
"./pitot-$target/pitot"
```

Do not use `cargo install pitot`: on crates.io that name belongs to an unrelated program. To remove pitot, run `cargo uninstall pitot`, or delete the binary, and then delete its history in `~/.local/state/pitot`.

To repeat the demo at the top, which uses the script [`demo/fetch-logs`](demo/fetch-logs), run pitot from a copy of the repository:

```bash
git clone https://github.com/The-Aethereal/rust-shell.git
cd rust-shell
cargo run --release
```

## A tour

### Finding the slow stage

Every stage of this pipeline takes about a second of wall time, and none uses noticeable CPU time, so neither number says who is to blame. `busy` does: it is the time a stage had input waiting and room to write, so that only the stage itself was holding things up.

```console
$ seq 3 | sh -c 'sleep 1; cat' | sort -r
3
2
1
$ flight
 #  exit          wall      cpu     busy         in        out  command
 1  0              1ms      0ms      1ms          -        6 B  seq 3
 2  0            1.00s      2ms    1.00s        6 B        6 B  sh -c 'sleep 1; cat'
 3  0            1.00s      0ms      1ms        6 B          -  sort -r
bottleneck: stage 2 (`sh -c 'sleep 1; cat'`), busy for 1.00s of 1.00s
```

### Partial data is never passed off as complete

The recorder keeps a limited amount of data. When something is missing, `peek` says so and exits with 1, and `resume` refuses unless you accept the risk with `--partial`.

```console
$ flight limit 1K
$ seq 1000 | tail -1
1000
$ peek 1 | wc -c
pitot: peek: incomplete: kept the first 1.0 KiB of 3.8 KiB
1024
$ resume 1 | tail -1
pitot: resume: incomplete: kept the first 1.0 KiB of 3.8 KiB
pitot: use `resume --partial 1 | ...` to continue with what was kept
```

### Job control

Ctrl-Z stops the whole pipeline and gives the terminal back to the shell. `fg` returns the terminal to the job, which carries on where it was.

```console
$ sleep 3 | wc -l
^Z
[1]+ Stopped    sleep 3 | wc -l
$ sleep 2 &
[2] 4711
$ jobs
[1]+ Stopped    sleep 3 | wc -l
[2]- Running    sleep 2 &
$ wait %2
$ fg
sleep 3 | wc -l
0
```

### Everyday shell use, and clear errors

```console
$ export NAME="two words"; echo "$NAME" | tr a-z A-Z
TWO WORDS
$ grep -q x /dev/null || echo "grep returned $?"
grep returned 1
$ echo hidden >/dev/null 2>&1 && echo ok
ok
$ sh -c 'kill -9 $$'; echo $?
pitot: sh -c 'kill -9 $$': killed by SIGKILL
137
$ nosuchcmd | wc -l
pitot: nosuchcmd: command not found
0
$ ls | | wc
pitot: syntax error: unexpected `|`
$ echo $(date)
pitot: syntax error: command substitution and arithmetic are not supported
$ set -e; rm -r build
pitot: syntax error: the builtin `set` is not supported
```

What the shell does not support, it refuses, whether it is syntax or a missing builtin, and a script ends there. It never runs a line that it only half understands.

## How it works

```mermaid
flowchart LR
  I[Input] --> L[Lexer and parser]
  L --> E[Executor]
  E --> S[Stages]
  E --> R[Relay]
  E --> J[Job table]
  S <--> R
  R --> F[flight, peek, resume]
  J --> F
```

| Files | Role |
|---|---|
| [`main.rs`](src/main.rs), [`editor.rs`](src/editor.rs) | Input: terminal with line editing, history and completion, or a script, or `-c` |
| [`lexer.rs`](src/lexer.rs), [`parser.rs`](src/parser.rs), [`ast.rs`](src/ast.rs) | Bytes to tokens to syntax tree. Tells unfinished input from wrong input |
| [`expand.rs`](src/expand.rs), [`glob.rs`](src/glob.rs), [`env.rs`](src/env.rs) | Tilde, variables, field splitting, file name patterns |
| [`exec.rs`](src/exec.rs), [`redirect.rs`](src/redirect.rs) | Forking, pipes, process groups, terminal handoff, redirections |
| [`jobs.rs`](src/jobs.rs) | The job table, and the only place that waits for children |
| [`relay.rs`](src/relay.rs) | The process between the stages of a recorded pipeline |
| [`flight.rs`](src/flight.rs) | What a recording means: is it complete, which stage was slow, the report |
| [`builtins.rs`](src/builtins.rs) | `cd`, `echo`, `jobs`, `fg`, `flight`, `peek` and the others |
| [`sys.rs`](src/sys.rs) | Every `unsafe` block, behind safe functions |

### The life of one command line

What happens between pressing Enter on `seq 9 | sort -r` and the next prompt:

```mermaid
sequenceDiagram
  participant U as Terminal
  participant S as pitot
  participant R as Relay
  participant A as seq
  participant B as sort
  U->>S: line of text
  Note over S: lex, parse, expand
  S->>R: create pipes, fork
  Note over S: hold back Ctrl-C and Ctrl-Z
  S->>A: fork into a new process group
  S->>B: fork into the same group
  Note over S: let the signals through again
  S->>U: hand the terminal to the group
  A->>R: writes its output
  R->>B: passes it on, counts it, keeps a copy
  A-->>S: exits
  B-->>S: exits
  Note over S: record status, wall and CPU time
  S->>U: take the terminal back, prompt
```

1. **Read.** If the input is unfinished, for example inside an open quote, the shell asks for another line. Wrong input is reported at once.
2. **Expand.** Variables are replaced just before the command runs, so `x=1; echo $x` sees the new value. Every part of a word remembers whether it was quoted, because only unquoted text is split or matched against file names.
3. **Connect.** Each stage gets its pipe ends, and *every* other copy is closed. One forgotten copy of a write end, and the reader would wait for end-of-file forever.
4. **Fork.** All stages join one process group, so that Ctrl-C reaches all of them and not the shell.
5. **Wait.** The shell accepts news from *any* child and files it in the job table, so nothing about background jobs is lost meanwhile.
6. **Take back the terminal**, with its settings, in case a program such as `vi` was killed and left them changed.

## The flight recorder in depth

A recorded pipeline has a pipe on each side of a relay process:

```text
stage 1 ──pipe──> relay ──pipe──> stage 2 ──pipe──> relay ──pipe──> stage 3 ──> terminal
                    │                                 │
              count and keep                    count and keep
```

It is one relay process for all links. It waits with `poll`, holds at most one 64 KiB buffer per link, and does not read more until that has been delivered. A slow reader therefore still slows its writer down, and an endless stream runs in constant memory.

### Choosing how to capture

The design was chosen by an experiment before the recorder was written. It is still in the repository: `cargo run --release --example capture_modes`.

| Method | Median MB/s | Verdict |
|---|---:|---|
| One direct pipe, no recording | 2144 | The baseline |
| Copy with `read` and `write`, keep nothing | 2304 | Copying itself costs no throughput |
| **Copy, keep the first 64 MiB in memory** | **2274** | **Chosen** |
| Copy, keep everything in memory | 262 | Memory is the cost, not copying |
| `splice`, keep nothing | 1537 | Zero-copy is slower here, and Linux-only |
| Copy, keep everything on disk (100 MB) | 674 | Slow, and leaves data on the disk |
| `tee` and `splice` to disk (100 MB) | 559 | The same, and Linux-only |

Why should an extra process not be slower? It adds a second buffer, so that writer and reader wait for each other less often, and it runs on another core. The [benchmarks](#benchmarks) show where this stops being true.

### When is a capture complete?

Only if the answer to all of these is yes. Otherwise `peek`, `flight` and `resume` say what is missing:

| Question | What you are told if not |
|---|---|
| Has the whole pipeline ended? | `the pipeline is still running` |
| Did the next stage read to the end? | `stage 2 stopped reading before stage 1 finished writing` |
| Did the writer end without being killed? | `stage 1 was killed by SIGKILL` |
| Was every byte kept? | `kept the first 1.0 KiB of 3.8 KiB` |
| Was the data that it worked on complete? | `stage 1's output was incomplete` |

The last question is easy to miss. If stage 2 is killed, stage 3 may still exit cleanly with a wrong result, so stage 3's capture is marked too. A plain non-zero exit does not count as damage, because `grep` returns 1 when it finds nothing. `flight` shows the exit code instead.

### Early exit

`yes | head -1` has to end. When `head` exits, the relay closes its side of the pipe from `yes`, whose next write then raises SIGPIPE, as it would without a relay. This also works while no data is moving, because the relay asks the kernel to be told about closed pipes.

### Continuing with `resume`

`resume 3 | sort -rn` starts a process that writes the kept output of stage 3 into a pipe, and connects the new stages to it. The new recording takes over stages 1 to 3, so the numbers stay the same, and you can repeat `resume 3 | ...` while you edit the end of the pipeline.

### Privacy

Captures have no name in the file system: they are in memory on Linux, and in a deleted file on macOS. They vanish with the shell, even after a crash. A line that starts with a space is neither recorded nor put into the history. `flight limit 0` keeps the numbers without the data.

## Hard problems and how they are solved

A shell that works in a demo is quick to write. Most of the work is in cases like these. Unless noted, each has a test, named in the last column.

### Processes and signals

| Problem | If ignored | What pitot does | Test |
|---|---|---|---|
| Code between `fork` and `exec` | In a program with threads, another thread may hold a lock that the child then waits for forever | Never starts a thread, so a forked child may safely run builtins. This is why the relay is a process | By design |
| Ctrl-C just after `fork` | The child still has the shell's signal handler, and the keypress is lost | Holds the signals back during the fork. They take effect once the child has its own settings | Too brief to test reliably |
| A stage reads the terminal before it owns it | It is stopped by SIGTTIN, now and then | Both the parent and the child set the process group and hand over the terminal | `each_job_is_a_process_group_and_gets_the_terminal_in_the_foreground` |
| A program dies in raw mode | No echo and no line breaks at the prompt | Saves the terminal's settings and restores them, but keeps changes by a command that ended normally, such as `stty` | `raw_mode_ends_with_a_program_that_is_killed_or_stopped` |
| Ctrl-C during `sleep 9 \|\| echo x` | The rest of the line runs, although the user wanted to stop | Remembers the interrupt itself and does not guess from exit status 130 | `ctrl_c_abandons_the_right_side_of_or` |
| The parent ignored SIGCHLD | The kernel discards exit statuses, and every failure looks like success | Restores the default at startup | `an_inherited_ignored_sigchld_does_not_hide_failures` |
| The shell exits | A script that started it never gets the terminal back | Returns the terminal to the group that had it before | `the_terminal_is_handed_back_on_exit` |

### Files and input

| Problem | If ignored | What pitot does | Test |
|---|---|---|---|
| `3>file` could overwrite one of the shell's own descriptors | Unrelated features break | Keeps its own descriptors at 10 and above. Scripts can only name 0 to 9, and get an error for one that they have not opened | `failed_redirections` |
| Commands share the script's input | A shell that reads ahead swallows data meant for `cat` | Reads a pipe one byte at a time. In a file it reads more and goes back | `commands_read_what_follows_them_in_the_input` |
| `echo a\\\` before `rm b` | The second line is an argument, and runs as a command | Counts backslashes instead of looking at the last two | `only_an_unescaped_backslash_continues_a_line` |
| A command of thousands of lines | Each new line has all lines before it parsed again: 4,000 lines take seconds | Keeps the lexer's state between lines | `time_grows_in_proportion_to_the_input` |
| File names that are not UTF-8 | A crash | Works on bytes throughout | `invalid_utf8_is_passed_through` |
| `cd link; cd ..` | Ends up next to the link's target | Tracks the logical path, as POSIX asks | `cd_follows_the_logical_path` |
| 200 stages with 256 descriptors | "Too many open files" | Makes each pipe just before it is needed | `a_pipeline_of_200_stages_fits_in_the_macos_descriptor_limit` |

### The recorder's promises

| Problem | If ignored | What pitot does | Test |
|---|---|---|---|
| The relay is killed | Readers see a normal end of data, and the pipeline succeeds with a wrong result | Notices, says so, and makes the pipeline fail | `a_pipeline_whose_relay_was_killed_fails` |
| `ulimit -f` applies to captures too | The kernel kills the relay in mid-stream | Loses only the capture, never the data | `a_file_size_limit_does_not_cut_the_pipeline_short` |
| A writer is killed in the background | Its output passes for complete until the shell looks | Collects news about children before every answer | `a_writer_killed_in_the_background_is_not_complete` |
| A leftover process holds a pipe open | The shell hangs | Waits for the stages only, and lets the relay finish by itself | `a_leftover_grandchild_does_not_hang_the_shell` |
| The relay inherits the shell's output | `pitot ... \| cat` waits for a background job | Closes every descriptor that the relay does not need | `the_relay_does_not_hold_inherited_descriptors` |
| Time spent stopped with Ctrl-Z | The wrong stage is called the bottleneck | Tells the relay when the job is stopped | `time_spent_stopped_is_not_counted` |

## Design decisions

| Decision | Alternatives | Why | What it costs |
|---|---|---|---|
| **One relay process** per pipeline | A thread, a loop in the shell, a `tee` per link | The shell stays single-threaded, and data keeps flowing while it waits at the prompt | One more fork, and all links share one core |
| **Keep a prefix** | The end, or a sample | Only a prefix can be fed to a new stage and still mean the same | The end of a huge log is not kept |
| **Never touch the last stage's output** | Record that as well | Programs still see a terminal, so colours, pagers and editors work | Bytes printed to the terminal are not counted, shown as `-` |
| **Complete only when proven** | Warn, or trust the exit status | A wrong answer is worse than none | It sometimes refuses data that would have been fine |
| **Bottleneck by busy time** | CPU time or wall time | Wall time is about the same for all stages, and CPU time misses waiting for disks and networks | Sampled, not exact |
| **Collect finished background jobs at the prompt** | A SIGCHLD handler | A handler would change the job table at arbitrary moments | A finished job stays a zombie until the next prompt |
| **Use a library for line editing** | Write one | It is a large problem of its own and says little about processes | One dependency |
| **Off in scripts** | Always on | Scripts have nobody to ask "what happened?" and should cost nothing extra | Turn it on with `PITOT_FLIGHT=on` |

[docs/INTERVIEW.md](docs/INTERVIEW.md) goes through the hard parts in more depth, with likely questions and answers. [docs/ROADMAP.md](docs/ROADMAP.md) says what may come next.

## Testing

`cargo test` runs 218 tests in about 15 seconds once built. CI runs them in debug and release builds on Linux and macOS, with rustfmt, and with clippy warnings of both Rust 1.91 and the current version treated as errors.

| Suite | Tests | What it checks |
|---|---:|---|
| Unit tests in [`src/`](src) | 44 | Lexer, parser, expansion, globbing, job states, one relay link at a time. Includes 30,000 random commands, which must give the same result line by line as all at once |
| [`compare_sh.rs`](tests/compare_sh.rs) | 4 | 381 scripts against dash, as `-c`, as a file and on standard input where possible. Then everything again with the recorder on, to prove that recording changes nothing |
| [`interactive.rs`](tests/interactive.rs) | 50 | Signals, job control, history and completion on a pseudo-terminal |
| [`recorder.rs`](tests/recorder.rs) | 52 | Counts, limits, endless streams, killed stages, a killed relay |
| [`regressions.rs`](tests/regressions.rs) | 31 | One for each bug of the original version. All 31 fail on it |
| [`cli.rs`](tests/cli.rs) | 36 | Redirections, variables, exit statuses, scripts, `cd`, failure cases, and how time grows with the input |
| [`readme.rs`](tests/readme.rs) | 1 | The examples in this file |

Three things keep these tests honest:

- **Deliberate differences are tested as well.** `compare_sh.rs` lists where pitot is meant to differ from dash, with a reason for each, and fails if one of them stops differing.
- **Regression tests must fail first.** Setting `PITOT_TEST_BIN` runs a suite against any other binary, which is how the regressions were checked against the original shell.
- **Interactive tests wait for facts.** They ask `ps` which process group owns the terminal before they press a key, and do not hope that a pause was long enough.

### What testing turned up

The first version that seemed to work had serious faults left. Two examples:

- **Failure turned into success.** Under `ulimit -f`, `seq 1000000 | wc -l` printed a wrong number with status 0: the kernel had killed the relay, and its readers saw what looked like the normal end of the data. Fixing this led to the rule that nothing counts as complete until everything has ended.
- **A bug that was not there.** On macOS, `cat` failed with "Interrupted system call" after Ctrl-Z and `fg`. A first fix in pitot changed nothing. Running the same keys through bash and zsh showed the same failure, so it is how macOS behaves. The fix was reverted, and both commits are still in the history.

## Benchmarks

Medians of 11 rounds, with the fastest and slowest in brackets, including shell start-up. Lower is better. Measured with `cargo bench --bench shells` on a laptop with an Intel Core i9-13900H, in WSL2 (Ubuntu 24.04, Linux 6.6, 7.6 GiB of memory), with Rust 1.92. `sh` is dash.

| workload | sh | bash | pitot, recorder off | pitot, recorder on |
|---|---:|---:|---:|---:|
| start and exit | 0.4 ms (0.3-0.6) | 0.8 ms (0.7-1.1) | 0.7 ms (0.5-1.1) | 0.6 ms (0.5-0.8) |
| 500 commands | 163.4 ms (140.8-198.2) | 213.6 ms (197.8-288.6) | 223.3 ms (206.2-305.8) | 221.8 ms (199.7-304.5) |
| 200 two-stage pipelines | 94.7 ms (90.8-106.8) | 117.8 ms (110.9-164.1) | 104.3 ms (100.6-119.8) | 137.2 ms (131.9-144.7) |
| 1 GiB, 2 stages, 128 KiB writes | 590.0 ms (564.5-663.2) | 579.4 ms (543.4-653.0) | 579.5 ms (550.9-610.2) | 484.6 ms (455.1-508.3) |
| 1 GiB, 5 stages, 128 KiB writes | 621.8 ms (585.3-672.4) | 623.9 ms (599.7-797.5) | 619.9 ms (596.5-1209.5) | 1538.9 ms (1497.3-1637.2) |
| 1M writes of 64 bytes | 419.3 ms (391.0-452.7) | 419.7 ms (404.3-458.5) | 426.8 ms (394.3-443.5) | 348.8 ms (333.4-373.7) |
| sort and count 2M lines | 675.3 ms (636.4-709.6) | 676.8 ms (626.7-746.9) | 652.6 ms (649.7-729.2) | 606.0 ms (585.4-654.7) |
| a command of 4,000 continued lines | 0.8 ms (0.6-1.3) | 2.5 ms (2.0-3.0) | 2.3 ms (2.0-3.0) | 2.4 ms (1.9-3.3) |
| a quoted string of 8,000 lines | 0.8 ms (0.7-1.2) | 2.0 ms (1.8-3.2) | 1.3 ms (1.2-2.0) | 1.4 ms (1.1-1.9) |
| a list of 4,000 lines | 1.7 ms (1.2-2.9) | 5.4 ms (4.0-6.6) | 5.1 ms (3.7-7.1) | 4.8 ms (3.7-12.0) |
| 100,000 short lines | 24.7 ms (22.4-29.0) | 88.9 ms (86.9-97.4) | 97.2 ms (91.6-111.8) | 94.2 ms (92.1-100.9) |
| 100,000 short lines, `sh <file` | 25.4 ms (23.9-28.6) | 94.1 ms (87.6-102.4) | 136.7 ms (134.1-153.4) | 136.6 ms (131.5-148.1) |

- **Typical use:** the recorder's cost disappears in the noise when the stages do real work, as in "sort and count 2M lines".
- **Starting recorded pipelines** takes about 0.2 ms more each, for the relay process and its pipes.
- **The worst case is moving raw data through many stages.** With five stages that do nothing but copy, recording makes the pipeline 2.5 times slower, because one relay process copies for all four links.
- **Two stages are faster recorded than not.** The relay's extra buffer lets the writer and the reader wait for each other less often. This is a side effect and not a feature.
- **Starting plain commands** is a little over a third slower than in dash and close to bash.
- **Long commands and long scripts** take about as long as in bash, and dash is faster than both. From `<file` pitot is slower than from a file argument, because it moves the file position back after each line for the commands that share it.

What the recorder is for: changing the last stages of a pipeline whose first stages are slow.

| editing the end of a pipeline | total time |
|---|---:|
| first run only | 599.9 ms (548.0-676.0) |
| first run, then the edited pipeline again | 1197.0 ms (1140.1-1290.4) |
| first run, then `resume 3 \| ...` | 644.9 ms (615.1-717.6) |

## Reference

### Commands of the shell itself

| Command | What it does |
|---|---|
| `flight` | Report on the last pipeline |
| `flight on`, `off`, `clear` | Turn recording on or off, forget the last recording |
| `flight limit [SIZE]` | Show or set how much data is kept per link, such as `64M`. With `0`, only the numbers |
| `peek N` | Print what stage N passed on. Exits with 1 if that is incomplete |
| `resume [--partial] N \| ...` | Continue from stage N's output with new stages |
| `jobs [-l]`, `fg [%N]`, `bg [%N]` | List jobs, continue one in the foreground or background. Also `%+`, `%-` and `%name` |
| `wait [%N or PID]` | Wait for background jobs |
| `cd [-L or -P] [DIR]`, `cd -`, `pwd [-P]` | Change and show the directory |
| `export`, `unset` | Manage variables |
| `. FILE` or `source FILE`, `eval` | Run commands from a file or a string in this shell |
| `command [-v or -V] NAME` | Run NAME, or say what it is |
| `umask [MASK]`, `shift [N]` | The mode of new files, in octal. Drop script arguments |
| `kill [-SIGNAL] PID or %N` | Send a signal to a process or a job |
| `echo [-n]`, `type`, `history`, `help`, `exit [N]`, `:` | As usual |

### Language

- **Pipelines and lists:** `|`, `&&`, `||`, `;`, `&`, `!`
- **Redirections:** `<`, `>`, `>|`, `>>`, `N>`, `N>&M`, `N>&-`, for descriptors 0 to 9
- **Parameters:** `$name`, `${name}`, `$1`, `$#`, `$@`, `$*`, `$?`, `$$`, `$!`, and assignments before a command
- **Quoting:** `'...'`, `"..."`, `\`, line continuation and comments
- **Expansion:** `~`, field splitting with `IFS`, and `*`, `?`, `[a-z]`, `[!x]`, `[[:digit:]]`

### Settings

| Variable | Meaning |
|---|---|
| `PITOT_FLIGHT` | `on`, `off`, or a size that also turns the recorder on |
| `PITOT_HISTORY` | The history file. The default is `~/.local/state/pitot/history`, or `pitot/history` in `$XDG_STATE_HOME`. An existing `~/.pitot_history` is still used. If it is empty, the history is not saved |

## Known limits

**The recorder**
- It is on by default only in interactive shells. Use `flight on` or `PITOT_FLIGHT=on` in scripts.
- It remembers one pipeline, the most recent. Data beyond `flight limit SIZE` per link (64 MiB unless changed) passes through but is not kept.
- Memory use can reach the limit times the number of links, for the last recording and for each one still running.
- The extra pipe lets a writer get up to about 128 KiB further ahead of its reader. A writer that would have been stopped by SIGPIPE may therefore finish instead.
- "in" counts bytes delivered to a stage's pipe. A stage such as `head` may not read them all.
- Captures are private from other users, but not from other programs you run, and they can be swapped to disk. Start a line with a space to keep it out of both the recording and the history, set `flight limit 0` to keep only the numbers, or use `flight clear`.
- Each link needs four descriptors while the pipeline starts. If they run out, the pipeline runs unrecorded, with a warning.
- On macOS the system does not say how full a pipe is, so "busy" is less precise there for a slow stage that uses little CPU.

**The shell**
- There is no startup file and no way to change the prompt.
- No `if`, loops, functions, subshells, here-documents, arithmetic, `$(...)` or `${name:-default}`. They are refused with an error and never misread.
- These builtins of POSIX sh are missing and refused in the same way: `alias`, `break`, `continue`, `exec`, `fc`, `getopts`, `hash`, `read`, `readonly`, `return`, `set`, `times`, `trap`, `ulimit`, `unalias`. So are `local`, `declare`, `shopt` and others of bash.
- Refused as well is bash syntax that means something else to sh: `{a,b}`, `$'...'`, `&>` and `<(...)`.
- `.` and `eval` take no redirections, except as part of a pipeline.
- No `CDPATH`.
- Background jobs are not sent SIGHUP when the terminal closes, so they keep running.
- Children always start with SIGPIPE at its default, even if whoever started pitot had it ignored. Rust changes the setting before `main` runs, so the original is not known.
- Finished background jobs are collected at the next prompt. `flight` then shows their wall time as an upper bound (`<3.10s`).

## Origin

This started from the [CodeCrafters](https://codecrafters.io) "Build your own shell" challenge. The [tutorial version](https://github.com/The-Aethereal/rust-shell/tree/54b4979) had about 370 lines and three builtins.

| | Tutorial version | Now |
|---|---|---|
| Parsing | Tokens examined ad hoc. `\| ls` crashed it | Lexer, parser and syntax tree. Bad input gives an error |
| Pipelines | External commands only, status always 0 | Any mix with builtins, with correct statuses |
| Ctrl-C | Killed the shell | Stops the job |
| End of input | Printed prompts forever | Ends the shell |
| Job control, redirections, variables | None | Complete within the [limits](#known-limits) above |
| Tests | None | 218, on Linux and macOS |

## License

[MIT](LICENSE)
