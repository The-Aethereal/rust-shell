//! Interactive input: line editing, history and completion, using rustyline.

use crate::builtins;
use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::FileHistory;
use rustyline::validate::Validator;
use rustyline::{Behavior, CompletionType, Config, Context, Editor, Helper};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::IsTerminal;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

pub enum Line {
    Text(String),
    /// Ctrl-C
    Interrupted,
    /// Ctrl-D, or the terminal went away.
    Eof,
}

pub struct LineEditor {
    editor: Editor<ShellHelper, FileHistory>,
    history: Option<PathBuf>,
}

impl LineEditor {
    pub fn new(history: Option<PathBuf>) -> rustyline::Result<LineEditor> {
        let behavior = if std::io::stdout().is_terminal() {
            Behavior::Stdio
        } else {
            Behavior::PreferTerm // the prompt goes to /dev/tty
        };
        let config = Config::builder()
            .behavior(behavior)
            .completion_type(CompletionType::List)
            .max_history_size(10_000)?
            .build();
        let mut editor = Editor::with_config(config)?;
        editor.set_helper(Some(ShellHelper {
            files: FilenameCompleter::new(),
            path: Vec::new(),
        }));
        if let Some(file) = &history {
            let _ = editor.load_history(file); // absent on the first run
        }
        Ok(LineEditor { editor, history })
    }

    pub fn past_lines(&self) -> Vec<String> {
        self.editor.history().iter().cloned().collect()
    }

    /// Adds a line to the history, unless it repeats the last one. Returns
    /// whether it was added.
    pub fn remember(&mut self, line: &str) -> bool {
        let added = self.editor.add_history_entry(line).unwrap_or(false);
        if let Some(file) = self.history.as_ref().filter(|_| added) {
            // Saved per line, so a crash or a second shell loses nothing.
            let _ = self.editor.append_history(file);
        }
        added
    }

    /// `path` is the shell's current `$PATH`, for completing command names.
    pub fn read_line(&mut self, prompt: &str, path: &[u8]) -> Line {
        if let Some(helper) = self.editor.helper_mut() {
            helper.path = path.to_vec();
        }
        match self.editor.readline(prompt) {
            Ok(line) => Line::Text(line),
            Err(ReadlineError::Interrupted) => Line::Interrupted,
            Err(ReadlineError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                crate::exec::warn("input is not valid UTF-8");
                Line::Interrupted
            }
            Err(_) => Line::Eof,
        }
    }
}

/// Escapes the characters that rustyline's file completion leaves alone but
/// this shell's syntax does not. Within quotes they need no escaping.
fn escape_rest(line: &str, start: usize, name: &str) -> String {
    if line[..start].ends_with(['"', '\'']) {
        return name.to_string();
    }
    let mut out = String::new();
    let mut escaped = false;
    for c in name.chars() {
        if "()*?[]#".contains(c) && !escaped {
            out.push('\\');
        }
        out.push(c);
        escaped = c == '\\' && !escaped;
    }
    out
}

struct ShellHelper {
    files: FilenameCompleter,
    path: Vec<u8>,
}

impl Helper for ShellHelper {}
impl Highlighter for ShellHelper {}
impl Validator for ShellHelper {}
impl Hinter for ShellHelper {
    type Hint = String;
}

impl Completer for ShellHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        if let Some(start) = command_start(&line[..pos]) {
            let prefix = &line[start..pos];
            let pairs = commands(&self.path, prefix)
                .into_iter()
                .map(|name| Pair {
                    replacement: format!("{name} "),
                    display: name,
                })
                .collect();
            return Ok((start, pairs));
        }
        let (start, mut pairs) = self.files.complete(line, pos, ctx)?;
        for pair in &mut pairs {
            pair.replacement = escape_rest(line, start, &pair.replacement);
        }
        Ok((start, pairs))
    }
}

/// If the word being typed is a command name, returns where it starts. Words
/// with a slash are paths, even in command position.
fn command_start(before: &str) -> Option<usize> {
    let start = before
        .rfind(|c: char| c.is_whitespace() || "|&;".contains(c))
        .map_or(0, |i| i + 1);
    let rest = before[..start].trim_end();
    let is_command = rest.is_empty() || rest.ends_with(['|', '&', ';']);
    (is_command && !before[start..].contains('/')).then_some(start)
}

fn commands(path: &[u8], prefix: &str) -> BTreeSet<String> {
    let mut found: BTreeSet<String> = builtins::names()
        .filter(|n| n.starts_with(prefix))
        .map(String::from)
        .collect();
    for dir in path.split(|&c| c == b':') {
        let entries = std::fs::read_dir(OsStr::from_bytes(dir));
        for entry in entries.into_iter().flatten().flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && name.starts_with(prefix)
                && std::fs::metadata(entry.path())
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            {
                found.insert(name);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_position() {
        for (line, want) in [
            ("", Some(0)),
            ("ec", Some(0)),
            ("ls | wc", Some(5)),
            ("a && b", Some(5)),
            ("a;b", Some(2)),
            ("echo fi", None),
            ("./x", None),
            ("ls ", None),
        ] {
            assert_eq!(command_start(line), want, "{line:?}");
        }
    }

    #[test]
    fn a_backslash_in_a_file_name_does_not_escape_what_follows() {
        assert_eq!(escape_rest("cat a", 4, "a[1]"), r"a\[1\]");
        // rustyline has already escaped the backslash that is in the name.
        assert_eq!(escape_rest("cat a", 4, r"a\\(b"), r"a\\\(b");
        assert_eq!(escape_rest("cat a", 4, r"a\(b"), r"a\(b");
        assert_eq!(escape_rest("cat \"a", 5, "a(b"), "a(b");
    }

    #[test]
    fn commands_come_from_builtins_and_path() {
        let found = commands(b"/bin:/usr/bin", "ec");
        assert!(found.contains("echo"));
        assert!(commands(b"/bin:/usr/bin", "s").contains("sh"));
        assert!(commands(b"", "nosuch").is_empty());
    }
}
