# How pitot works, and why

This guide is for explaining the code in an interview. Each section covers one hard part: what the problem is, what the code does, and what else could have been done. Questions with short answers follow at the end. Functions are named so that you can search for them.

## 1. From text to processes

`Shell::run_input` in [`main.rs`](../src/main.rs) reads a line and gives it to a `parser::Source`, which holds the lines of the current command. There are three outcomes:

- **A syntax tree:** run it.
- **`SyntaxError::Invalid`:** more input cannot help (`ls | | wc`). Report it.
- **`SyntaxError::Incomplete`:** more input could help (an open quote, or a line ending in `|`). Read another line. At end of input this becomes an error.

That one distinction gives the `> ` prompt, multi-line scripts and good error messages without separate code for each.

A command can have thousands of lines, so a new line must not cost more because of the ones before it. The lexer keeps its state between lines, down to the open quote, and the parser checks only what follows the last `|`, `&&` or `||` until the command is complete. The first version parsed everything again for each line, and 4,000 lines took over three seconds.

The **lexer** resolves quotes and escapes but keeps a `quoted` flag on each part of a word, because quoting matters again later. In `"$x"*` only the star may match file names. The **parser** is recursive descent, with one function per grammar rule. **Expansion** runs just before a command does, because `x=1; echo $x` has to see the new value.

Everything is bytes (`Vec<u8>`), not `String`. Unix file names need not be valid UTF-8, and the original version crashed on such input.

## 2. Starting a pipeline

`Shell::launch` in [`exec.rs`](../src/exec.rs) forks once per stage. Four details matter.

**Pipe ends must be closed everywhere they are not used.** A reader sees end-of-file only when *every* copy of the write end is closed. One forgotten copy, in the shell or in another stage, and `cat | wc` hangs forever. Pipes are therefore close-on-exec, each child drops the ends of other stages, and the parent drops a stage's ends as soon as it has forked it.

**What may run between `fork` and `exec`?** In a multi-threaded program almost nothing, because another thread may have held the allocator's lock at the moment of the fork, and in the child nobody will ever release it. pitot never starts a thread, so its children may run ordinary Rust. That is what lets `echo hi | wc -c` run the builtin `echo` in a forked child. This single fact also shaped the recorder (section 4).

**Signals.** The interactive shell ignores or handles Ctrl-C, Ctrl-Z and others. Ignored signals stay ignored across `exec`, so the child must restore the defaults first. There is a gap: the child owns the terminal for a moment before it has done so, and a Ctrl-C in that gap would be lost. `Blocked::around_fork` blocks these signals during the fork. A blocked signal waits, and takes effect once the child has restored the defaults.

**Descriptors.** User redirections can only name 0 to 9. The shell keeps its own long-lived descriptors at 10 and above (`sys::internal_dup`), so `3>file` cannot overwrite one. A builtin with a redirection does not change the shell's descriptors at all: it looks up where to write in an `Fds` value.

## 3. Job control

The terminal has one *foreground process group*. Ctrl-C and Ctrl-Z go to that whole group, and a background process that reads the terminal is stopped with SIGTTIN. Job control means keeping three things in agreement: process groups, the terminal's foreground group, and the shell's job table.

**Race 1: joining the group.** The child calls `setpgid`, and so does the parent. Either may run first, and both need the group to exist: the child before `exec`, the parent before it forks the next stage into the same group. The second call is harmless.

**Race 2: owning the terminal.** The child also calls `tcsetpgrp` for itself. If only the parent did, a fast command could read the terminal before the handover and be stopped. All of them first check that the shell still has the terminal. In `bash | tee log`, a late `tee` would otherwise often take it away from a command that the inner shell has already started. Checking and handing over are two system calls, so this makes the race very unlikely and not impossible.

**Race 3: a first stage that exits at once.** In `true | sleep 1`, the group is named after `true`. If the shell collected it before `sleep` joined, the group would be gone. The shell never waits while it is still launching, so the dead leader stays a zombie and keeps the group alive.

**One place calls wait.** `Jobs::collect` accepts a change from *any* child and files it in the table. If the shell waited only for the foreground job, a background job that ended meanwhile would be lost or misreported.

**Taking the terminal back.** After a job stops or dies, `Terminal::take_back` restores the terminal's settings, since `vi` may have left it in raw mode. After a normal exit the new settings are kept, because `stty` is supposed to have an effect. `fg` gives a stopped job its own settings back *before* sending SIGCONT, so that it wakes up in the terminal it left.

**The `wait` builtin** has a classic race: a Ctrl-C that arrives just before the blocking call is noticed only after it. `ChildWatch` keeps the signals blocked and uses `sigsuspend`, which unblocks and sleeps in one atomic step.

## 4. The flight recorder

### Where the copying happens

Something has to sit between the stages. These were the options:

| Option | Problem |
|---|---|
| A thread in the shell | Forking from a multi-threaded process breaks the rule in section 2 |
| A loop in the shell | Works in the foreground. After Ctrl-Z and `bg`, the shell is waiting for the next command and the pipeline would stall |
| `tee` processes between stages | One extra process per link, no timing information, and the data goes to named files |
| Run stages one after another, as tapper does | `yes \| head` never ends, and nothing runs in parallel |
| **One relay process per pipeline** | One extra fork. Chosen |

[`relay.rs`](../src/relay.rs) is a `poll` loop over non-blocking pipes. For each link it holds at most one 64 KiB buffer, and it reads more only after the buffer has been delivered. So a slow reader slows its writer down, as in a direct pipe, and an endless stream uses constant memory.

### How to copy

`splice` moves data between pipes without copying it through the process, and `tee` duplicates it. The experiment in [`capture_modes.rs`](../examples/capture_modes.rs) measured them against plain `read` and `write`:

| Method (2000 MB, 64 KiB writes) | Median MB/s | All five runs |
|---|---:|---|
| One direct pipe, no relay | 2144 | 1830 to 2358 |
| `read` + `write`, keeping nothing | 2304 | 2097 to 2466 |
| **`read` + `write`, keeping the first 64 MiB in memory** | **2274** | 541 to 2540 |
| `read` + `write`, keeping everything in memory | 262 | 136 to 1064 |
| `splice`, keeping nothing | 1537 | 1396 to 1705 |

| Method (100 MB) | Median MB/s | All five runs |
|---|---:|---|
| One direct pipe, no relay | 2113 | 1529 to 2538 |
| `read` + `write`, keeping everything on disk | 674 | 387 to 685 |
| `tee` + `splice`, keeping everything on disk | 559 | 541 to 631 |

(Same machine as in the README. The runs that fill memory vary a lot.) Three conclusions: plain copying is not slower than a direct pipe, keeping *everything* is what costs, and the zero-copy calls gain nothing here.

Why is a relay not slower? A direct pipe also copies the data twice, in and out of the kernel, and the relay adds a second buffer that lets writer and reader run more independently. Plain copying is portable, too.

### Early exit

In `yes | head -1`, `head` exits first. The relay notices, either from EPIPE on a write or from `poll` reporting a hang-up when nothing is being written. It then closes its end of the pipe from `yes`, whose next write raises SIGPIPE as usual. Without the `poll` part, an idle writer would never learn that its reader had left.

### When is a capture complete?

Showing partial data as if it were everything would be worse than showing nothing. `flaw` in [`flight.rs`](../src/flight.rs) calls a capture complete only if all of this holds:

1. The relay has ended, so its counters are final.
2. The writer has been collected and was not killed by a signal.
3. The writer closed its output, and the reader did not leave before that.
4. Every byte was kept.

`mark_upstream_flaws` then passes problems on: if stage 2 was killed, stage 3's output is suspect however cleanly it exited. An ordinary non-zero exit is *not* a flaw, because `grep` returns 1 when it finds nothing. `flight` shows the exit code instead.

If the relay itself is killed, its readers see a normal end-of-file and exit with 0. `Shell::final_status` checks for that, prints a message and makes the pipeline fail.

### Which stage is the bottleneck?

All stages of a streaming pipeline take about the same wall time, so that says nothing. CPU time misses a stage that waits for a network. The relay sees something better: whether each link is empty or full. A stage is *busy* when it has input waiting and room for output, because then nothing but the stage itself holds things up. The stage that is busy for longest is the bottleneck.

Two corrections are made. The relay cannot see processes exit, so the shell adjusts for the time between a stage's exit and the relay's end. And a stage that reads all its input and then computes looks starved from outside, so "busy" is never less than its CPU time.

### `resume`

`resume 2 | sort` starts a process that writes the kept output of stage 2 into a pipe, and connects the new stages to it. The new recording takes stages 1 and 2 over from the old one, so the numbers stay the same and `resume 2 | ...` can be repeated while you edit. Captures are shared by reference count, not copied.

## 5. Questions

**Why did you write the job control yourself but use rustyline?**
Processes, signals and terminals are what the project is about. Line editing is a large, separate problem (key bindings, Unicode widths, redrawing) that says little about systems programming.

**How do you know that it behaves like sh?**
`compare_sh.rs` runs 381 scripts through pitot and dash and compares output, status and the files left behind. A second list holds the deliberate differences and checks that they still differ. The suite runs again with the recorder on, to show that recording does not change results. Before the first release, tens of thousands of random scripts were compared as well, with bash as the tie-breaker. That found what nobody had thought of writing down, such as three backslashes at the end of a line.

**What does the recorder cost?**
See the benchmarks in the README. Starting processes and typical text processing hardly change. The worst case is raw throughput: pipelines that do nothing but move data at gigabytes per second, above all with many stages, because one relay copies for every link.

**Why is it off in scripts?**
A script has nobody to ask "what happened?", should not hold data in memory without a reason, and should behave as closely as possible to `sh`.

**What if someone pipes 100 GB through it?**
The first 64 MiB per link are kept and the rest is only counted. `peek` prints what it has and exits with 1. `resume` refuses without `--partial`.

**Why keep the beginning and not the end?**
Only a prefix can be fed to `sort` or `awk` and mean the same as the original start of the stream. The end would be better for a human reading a log, but not for `resume`.

**What about passwords in a pipeline?**
Captures live in memory without a name, so other users cannot open them and a crash leaves nothing behind. Other programs of the same user can reach them through `/proc`, as they can reach the shell's own memory. A leading space keeps a line out of the recording and the history.

**What is a zombie, and can your shell leave any?**
A process that has exited but whose status has not been collected. Children are collected while waiting and before each prompt, so a finished background job can remain a zombie until the next prompt. A SIGCHLD handler could collect it at once, but would have to update the job table at an arbitrary moment, which needs either signal-safe data structures or blocking the signal almost everywhere. The delay is harmless.

**How many `unsafe` blocks are there, and why?**
Ten, all in [`sys.rs`](../src/sys.rs): `fork`, `_exit`, `dup2`, `close`, taking or borrowing raw descriptors, `ioctl(FIONREAD)`, `wait4` with its zeroed struct, and `sigaction`. Each states why it is sound. The rest of the program cannot cause undefined behaviour.

**Why `wait4` and not `waitpid`?**
It also returns the resource usage of that one child. `getrusage(RUSAGE_CHILDREN)` only gives a total for all children.

**What was the hardest bug?**
The recorder could turn failure into success. If the relay died, for example from SIGXFSZ under `ulimit -f`, the readers saw a clean end-of-file, and `seq 1000000 | wc -l` printed a wrong number with status 0. The fix has three parts: ignore the signal so that only the capture is affected, notice when a relay does not exit normally, and never call a capture complete before everything has ended. The tests `a_file_size_limit_does_not_cut_the_pipeline_short` and `a_pipeline_whose_relay_was_killed_fails` cover it.

**What differs between Linux and macOS?**
macOS has no `memfd_create`, so captures are files that are unlinked right after they are created. It has no `pipe2`, so close-on-exec is set separately, which is safe with one thread. `poll` reports a departed reader only if asked in a particular way (`reader_is_gone`). And a pipe's fill level cannot be read from the write end, which makes "busy" less precise. One difference first looked like a bug in pitot: on macOS a terminal read that was stopped and continued fails with EINTR, so `cat` ends after Ctrl-Z and `fg`. bash and zsh behave the same way there.

**Tell me about a time you were wrong.**
That EINTR failure. The first idea was that pitot restored signal defaults without `SA_RESTART`, and a commit "fixed" that. The test still failed. The next step should have come first: running the same keys through bash and zsh on the same machine. Both failed too, so nothing in pitot was at fault. The wrong fix was reverted, and the test now uses a job that does not read the terminal.

**How do you test a race condition?**
Some can be made visible. Most interactive tests ask `ps` for the terminal's foreground group before pressing a key, and `many_short_commands_get_the_right_status` runs many jobs that end at once. Others cannot be hit on demand, such as a Ctrl-C in the moment between `fork` and `exec`, or a process ID that is reused. For those the argument has to come from the design: signals stay blocked across the fork, and a finished process is never matched again. These have no automated test.

**What would you do next?**
Subshells and `$(...)`, since `fork` and the syntax tree already support the idea. For the recorder, more than one remembered pipeline, with a single memory budget for all of them. [ROADMAP.md](ROADMAP.md) has the full list.

**What is wrong with it?**
The README lists the known limits. The most important ones are that the shell language is a subset of POSIX, that the memory limit is per link and not in total, and that the bottleneck is sampled and not exact.
