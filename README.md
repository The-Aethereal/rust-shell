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

## What it does

- **Flight recorder:** `flight` reports each stage's exit status or signal, wall and CPU time, bytes in and out, and the bottleneck. `peek N` prints what stage N passed on. `resume N | ...` continues from it. Data that was cut short is never presented as complete.
- **Job control:** `&`, `jobs`, `fg`, `bg`, `wait`, Ctrl-Z and Ctrl-C, with a process group per job and terminal handoff. This is the shell's own code, not a library's.
- **Shell language:** pipelines, `&&`, `||`, `;`, `!`, redirections (`>` `>>` `<` `2>` `2>&1` and any descriptor from 0 to 9), variables, `export`, `$?` `$$` `$!` `$#` `$@` `$*`, quoting, field splitting and globbing. It follows POSIX sh where they overlap.
- **Interactive use:** line editing, history, and tab completion for commands and files. Also `pitot script.sh` and `pitot -c '...'`.

## Build and run

Needs Rust 1.91 or newer, on Linux, macOS or WSL.

```bash
git clone https://github.com/The-Aethereal/rust-shell.git
cd rust-shell
cargo run --release
```

## Architecture

```mermaid
flowchart LR
  I[Input: terminal, script, -c] --> L[lexer] --> P[parser] --> E[executor]
  E --> X[expansion]
  E -->|fork, exec| S[stages]
  E --> J[job table]
  E -->|fork| R[relay]
  S <-->|pipes| R
  R --> C[(captures and counters)]
  C --> F[flight, peek, resume]
```

| File | Role |
|---|---|
| [`lexer.rs`](src/lexer.rs), [`parser.rs`](src/parser.rs), [`ast.rs`](src/ast.rs) | Bytes to tokens to syntax tree. Tells unfinished input from wrong input |
| [`expand.rs`](src/expand.rs), [`glob.rs`](src/glob.rs), [`env.rs`](src/env.rs) | Variables, field splitting, pathname expansion |
| [`exec.rs`](src/exec.rs), [`redirect.rs`](src/redirect.rs) | Forking, pipes, process groups, terminal handoff, redirections |
| [`jobs.rs`](src/jobs.rs) | The job table and the only place that calls wait |
| [`relay.rs`](src/relay.rs) | The process between the stages of a recorded pipeline |
| [`flight.rs`](src/flight.rs) | What the recording means: completeness, bottleneck, report |
| [`builtins.rs`](src/builtins.rs), [`editor.rs`](src/editor.rs), [`main.rs`](src/main.rs) | Builtins, line editing, input loop |
| [`sys.rs`](src/sys.rs) | Every `unsafe` block, each with its justification |

A recorded pipeline has a pipe on each side of a relay process, which copies the data, counts it and keeps the first 64 MiB per link:

```text
stage 1 ──pipe──> relay ──pipe──> stage 2 ──pipe──> relay ──pipe──> stage 3 ──> terminal
```

## Design decisions

| Decision | Why | What it costs |
|---|---|---|
| **The relay is a separate process**, not a thread or a loop in the shell | The shell stays single-threaded, so a forked child may safely run builtins. Data keeps flowing while the shell waits at the prompt | One more fork per pipeline |
| **Copy with `read` and `write`**, not `tee` and `splice` | In [the experiment](examples/capture_modes.rs) that led to this design, copying was as fast as a direct pipe. `splice` was not faster and is Linux-only | The relay uses CPU time of its own |
| **Keep a prefix in memory** (memfd on Linux, an unlinked file on macOS) | Only a prefix can be fed to a new stage and still mean the same. Nothing has a name on disk, so nothing is left behind | Memory: up to 64 MiB for each link |
| **Never touch the last stage's output** | Programs still see a terminal, so colours, pagers and editors work | The bytes it prints to the terminal are not counted (shown as `-`) |
| **Complete only when proven:** the pipeline has ended, the writer closed its output and was not killed, and everything was kept | Otherwise `peek` exits with 1 and `resume` refuses, unless given `--partial` | Some refusals are stricter than necessary |
| **Bottleneck = longest "busy" time**, when a stage had input waiting and room to write | Every stage of a pipeline has about the same wall time, and CPU time misses a stage that waits for a disk or a network | It is sampled, not exact |

[docs/INTERVIEW.md](docs/INTERVIEW.md) explains the hard parts and the alternatives in more depth.

## Benchmarks

Medians of 11 rounds, with the fastest and slowest in brackets, including shell start-up. Lower is better. Measured with `cargo bench --bench shells` on a laptop with an Intel Core i9-13900H, in WSL2 (Ubuntu 24.04, Linux 6.6, 7.6 GiB of memory), with Rust 1.92. `sh` is dash.

| workload | sh | bash | pitot, recorder off | pitot, recorder on |
|---|---:|---:|---:|---:|
| start and exit | 0.5 ms (0.4-0.6) | 0.8 ms (0.7-1.2) | 0.6 ms (0.5-1.0) | 0.7 ms (0.5-0.8) |
| 500 commands | 171.0 ms (144.2-211.8) | 211.3 ms (203.7-274.4) | 227.5 ms (214.9-271.0) | 232.1 ms (206.5-262.4) |
| 200 two-stage pipelines | 105.0 ms (93.8-111.7) | 120.0 ms (114.1-134.5) | 113.6 ms (104.7-124.6) | 147.7 ms (133.6-157.8) |
| 1 GiB, 2 stages, 128 KiB writes | 601.6 ms (563.0-688.2) | 610.4 ms (557.7-768.7) | 587.9 ms (561.9-659.9) | 482.3 ms (447.3-537.8) |
| 1 GiB, 5 stages, 128 KiB writes | 636.7 ms (597.9-681.6) | 627.4 ms (609.6-666.2) | 635.6 ms (608.4-696.1) | 1542.3 ms (1500.4-1651.3) |
| 1M writes of 64 bytes | 428.9 ms (410.0-457.9) | 430.9 ms (405.0-478.7) | 420.0 ms (404.1-451.6) | 364.0 ms (346.4-376.1) |
| sort and count 2M lines | 673.1 ms (636.6-710.6) | 685.7 ms (648.5-724.1) | 671.9 ms (641.8-692.8) | 599.5 ms (571.6-654.2) |

- **Typical use:** the recorder's cost disappears in the noise when the stages do real work, as in the last row.
- **Starting recorded pipelines** takes about 0.2 ms more each, for the relay process and its pipes.
- **The worst case is moving raw data through many stages.** With five stages that do nothing but copy, recording makes the pipeline 2.4 times slower, because one relay process copies for all four links.
- **Two stages are faster recorded than not.** The relay's extra buffer lets the writer and the reader wait for each other less often. This is a side effect and not a feature.
- **Starting plain commands** is about a third slower than in dash and close to bash.

What the recorder is for: changing the last stages of a pipeline whose first stages are slow.

| editing the end of a pipeline | total time |
|---|---:|
| first run only | 591.5 ms (574.3-608.0) |
| first run, then the edited pipeline again | 1181.2 ms (1163.3-1217.6) |
| first run, then `resume 3 \| ...` | 629.5 ms (601.8-661.9) |

## Tests

`cargo test` runs all of these. CI runs them on Linux and macOS, together with rustfmt and clippy with warnings denied.

| Suite | What it checks |
|---|---|
| [`compare_sh.rs`](tests/compare_sh.rs) | 334 scripts give the same output, exit status and files as dash (`sh` on Debian and Ubuntu), with the recorder off and on |
| [`interactive.rs`](tests/interactive.rs) | Signals, job control, history and completion on a real pseudo-terminal |
| [`recorder.rs`](tests/recorder.rs) | The recorder, including killed stages, a killed relay, limits and endless streams |
| [`regressions.rs`](tests/regressions.rs) | One test for each bug of the original implementation. All of them fail on it |
| [`cli.rs`](tests/cli.rs) | Everything else, end to end |
| [`readme.rs`](tests/readme.rs) | Runs the examples in this file and compares the output, except for the times |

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
- No `if`, loops, functions, subshells, here-documents, arithmetic, `$(...)` or `${name:-default}`. They are refused with an error and never misread.
- No aliases, no `CDPATH`, and `kill` takes process IDs but not `%1`.
- Background jobs are not sent SIGHUP when the terminal closes, so they keep running.
- Children always start with SIGPIPE at its default, even if whoever started pitot had it ignored. Rust changes the setting before `main` runs, so the original is not known.
- Finished background jobs are collected at the next prompt. `flight` then shows their wall time as an upper bound (`<3.10s`).

## Origin

This started from the [CodeCrafters](https://codecrafters.io) "Build your own shell" challenge. The tutorial version is in the [first commits](https://github.com/The-Aethereal/rust-shell/commits/54b4979); the lexer, executor, job control and recorder have been written since.
