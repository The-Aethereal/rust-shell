# rust-shell

A small Unix shell in Rust, written to learn how shells work underneath: processes, `fork`/`exec`, pipes and file descriptors. It started from the CodeCrafters "Build your own shell" challenge.

```console
$ echo "hello   world"
hello   world
$ type echo
echo is a shell builtin
$ type ls
ls is /usr/bin/ls
$ ls / | sort | head -2
bin
boot
$ nosuchcmd
nosuchcmd: command not found
```

## What works

- **Pipelines of any length** (`a | b | c`), built directly on `pipe`, `fork`, `dup2`, `execvp` and `waitpid` through the `nix` crate
- **External commands**, found by searching `PATH` for an executable file
- **Builtins:** `echo`, `type`, `exit`
- **Single and double quotes**, including quoted parts inside a word

## How it works

```mermaid
flowchart LR
  A[Read line] --> B[Tokenizer]
  B --> C{First word}
  C -->|builtin| D[Run in the shell]
  C -->|external| E{Has a pipe?}
  E -->|no| F[Spawn and wait]
  E -->|yes| G[Pipeline executor]
```

| File | Role |
|---|---|
| [`src/main.rs`](src/main.rs) | The read-eval loop and builtins |
| [`src/tokenizer.rs`](src/tokenizer.rs) | Splits a line into words and pipes, and handles quotes |
| [`src/type_command.rs`](src/type_command.rs) | `type`, and the `PATH` lookup |
| [`src/external_commands.rs`](src/external_commands.rs) | Runs one command, or hands a pipeline to the executor |
| [`src/pipe.rs`](src/pipe.rs) | The pipeline executor |

For a pipeline, the shell creates a pipe between each pair of neighbouring commands and forks once per command. Each child connects its stdin and stdout to the right pipe ends with `dup2`, then calls `execvp`. The parent closes its copies of the pipe ends as it goes. If it kept a write end open, the reader on the other side would never see end-of-file and the pipeline would hang.

## Build and run

Needs Rust 1.91 or newer, on Linux, macOS or WSL.

```bash
git clone https://github.com/The-Aethereal/rust-shell.git
cd rust-shell
cargo run
```

## Not supported yet

- Redirection (`>`, `<`)
- Builtins inside a pipeline (`echo hi | wc` prints the text instead of piping it)
- A line that starts with `|`, which currently crashes the shell
- Background jobs (`&`) and job control
- `cd`, variables, backslash escapes and tab completion
