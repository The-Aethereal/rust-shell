//! Interactive input: line editing, history and completion, using rustyline.

use crate::ast::Bytes;
use crate::builtins;
use crate::exec::warn;
use nix::unistd::{AccessFlags, access};
use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::FileHistory;
use rustyline::validate::Validator;
use rustyline::{Behavior, CompletionType, Config, Context, Editor, Helper};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::io::{ErrorKind, IsTerminal};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
    pub fn new(mut history: Option<PathBuf>) -> rustyline::Result<LineEditor> {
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
            programs: RefCell::default(),
        }));
        if let Some(file) = &history {
            let writable = |path: &Path| match access(path, AccessFlags::W_OK) {
                Ok(()) => None,
                Err(e) => Some(crate::sys::reason(e)),
            };
            let problem = match editor.load_history(file) {
                // The first run: is there a directory to put it into?
                Err(ReadlineError::Io(e)) if e.kind() == ErrorKind::NotFound => file
                    .parent()
                    .and_then(|dir| match dir.as_os_str().is_empty() {
                        true => writable(Path::new(".")),
                        false => writable(dir),
                    }),
                // Adding to a file that cannot be read would fail each time.
                Err(e) => Some(e.to_string()),
                Ok(()) => writable(file),
            };
            if let Some(why) = problem {
                let file = file.display();
                warn(&format!("the history is not saved: {file}: {why}"));
                history = None;
            }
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
            helper.programs.get_mut().checked = false;
        }
        match self.editor.readline(prompt) {
            Ok(line) => Line::Text(line),
            Err(ReadlineError::Interrupted) => Line::Interrupted,
            Err(ReadlineError::Io(e)) if e.kind() == ErrorKind::InvalidData => {
                warn("input is not valid UTF-8");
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
    programs: RefCell<Programs>,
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
            let found = self.programs.borrow_mut().matching(&self.path, prefix);
            let pairs = found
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

/// The names in the directories of `$PATH`, kept between completions. In WSL,
/// `$PATH` usually has dozens of Windows directories, where listing one takes
/// milliseconds.
#[derive(Default)]
struct Programs {
    dirs: HashMap<Bytes, Listing>,
    /// The listings have been compared with the disk for this command line.
    checked: bool,
}

struct Listing {
    /// Changes when a file is added or removed, or when the entry in `$PATH`
    /// leads to another directory. `None` if the directory cannot be read, so
    /// that it is tried again.
    version: Option<Version>,
    /// Each name, and whether it has been seen to be an executable file.
    names: Vec<(String, bool)>,
}

/// Device, inode and time of the last change. The time alone would not do: in
/// some package managers, every directory has the same.
type Version = (u64, u64, SystemTime);

impl Listing {
    fn read(dir: &OsStr, version: Option<Version>) -> Listing {
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        let names = entries.filter_map(|e| Some((e.file_name().into_string().ok()?, false)));
        Listing {
            version,
            names: names.collect(),
        }
    }
}

impl Programs {
    /// The builtins and programs whose names start with `prefix`.
    fn matching(&mut self, path: &[u8], prefix: &str) -> BTreeSet<String> {
        let builtins = builtins::names().filter(|n| n.starts_with(prefix));
        let mut found: BTreeSet<String> = builtins.map(String::from).collect();
        for dir in path.split(|&c| c == b':') {
            let name = OsStr::from_bytes(dir);
            if !self.checked || !self.dirs.contains_key(dir) {
                let meta = std::fs::metadata(name).ok();
                let version = meta.and_then(|m| Some((m.dev(), m.ino(), m.modified().ok()?)));
                let known = self.dirs.get(dir).and_then(|l| l.version);
                if version.is_none() || known != version {
                    self.dirs.insert(dir.to_vec(), Listing::read(name, version));
                }
            }
            let Some(listing) = self.dirs.get_mut(dir) else {
                continue;
            };
            for (file, is_program) in &mut listing.names {
                if file.starts_with(prefix) && !found.contains(file) {
                    *is_program = *is_program || is_executable(&Path::new(name).join(&file));
                    if *is_program {
                        found.insert(file.clone());
                    }
                }
            }
        }
        self.checked = true;
        found
    }
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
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
        let mut programs = Programs::default();
        let found = programs.matching(b"/bin:/usr/bin", "ec");
        assert!(found.contains("echo"));
        assert!(programs.matching(b"/bin:/usr/bin", "s").contains("sh"));
        assert!(programs.matching(b"", "nosuch").is_empty());
    }

    /// Nix gives all directories the same time and switches a symbolic link.
    #[test]
    fn remembered_programs_belong_to_one_directory() {
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().join("profile");
        let mut programs = Programs::default();
        for (dir, program) in [("one", "zz-one"), ("two", "zz-two")] {
            let dir = temp.path().join(dir);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join(program), "").unwrap();
            std::fs::set_permissions(dir.join(program), PermissionsExt::from_mode(0o755)).unwrap();
            let same = std::fs::File::open(&dir).unwrap();
            same.set_modified(SystemTime::UNIX_EPOCH).unwrap();
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            programs.checked = false;
            let found = programs.matching(link.as_os_str().as_bytes(), "zz-");
            assert_eq!(found.into_iter().collect::<Vec<_>>(), [program]);
        }
    }

    #[test]
    fn remembered_programs_follow_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().as_os_str().as_bytes();
        let add = |name: &str, mode| {
            let file = dir.path().join(name);
            std::fs::write(&file, "").unwrap();
            std::fs::set_permissions(&file, PermissionsExt::from_mode(mode)).unwrap();
        };
        let mut programs = Programs::default();
        let mut next_line = || {
            programs.checked = false;
            programs
                .matching(path, "zz-")
                .into_iter()
                .collect::<Vec<_>>()
        };
        add("zz-a", 0o755);
        add("zz-b", 0o644);
        assert_eq!(next_line(), ["zz-a"]);
        std::thread::sleep(std::time::Duration::from_millis(20)); // a later timestamp
        add("zz-c", 0o755);
        add("zz-b", 0o755); // does not change the directory
        assert_eq!(next_line(), ["zz-a", "zz-b", "zz-c"]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::remove_file(dir.path().join("zz-a")).unwrap();
        assert_eq!(next_line(), ["zz-b", "zz-c"]);
    }
}
