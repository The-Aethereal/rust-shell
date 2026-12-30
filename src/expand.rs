//! Word expansion, in the order POSIX gives: tilde, parameters, field
//! splitting, pathname expansion. Quote removal has already happened in the
//! lexer, which marks each part as quoted or not.

use crate::ast::{Bytes, Param, Part, Word};
use crate::env::Env;
use crate::glob;
use crate::parser::{as_assignment, plain};
use std::os::unix::ffi::OsStringExt;

pub const DEFAULT_IFS: &[u8] = b" \t\n";

/// A byte and whether it was quoted. Quoted bytes are never glob characters.
pub type QByte = (u8, bool);

/// Expands the words of a command. `NAME=value` after `export` is treated like
/// any other assignment, so `export a=$b` does not split the value.
pub fn command(env: &Env, words: &[Word]) -> Vec<Bytes> {
    let names = words.iter().take_while(|w| plain(w) == Some(b"command"));
    let first = names.count();
    if words.get(first).and_then(plain) != Some(b"export") {
        return fields(env, words);
    }
    let (start, args) = words.split_at(first + 1);
    let mut out = fields(env, start);
    for word in args {
        match as_assignment(word) {
            Some((name, value)) => {
                out.push([&name, b"=".as_slice(), &assigned(env, &value)].concat())
            }
            None => out.extend(fields(env, std::slice::from_ref(word))),
        }
    }
    out
}

/// Expands words into command arguments.
pub fn fields(env: &Env, words: &[Word]) -> Vec<Bytes> {
    let mut out = Vec::new();
    for field in words.iter().flat_map(|w| split(env, w)) {
        let matches = glob::expand(&field);
        if matches.is_empty() {
            out.push(unquote(&field)); // POSIX: no match leaves the pattern as is
        } else {
            out.extend(matches);
        }
    }
    out
}

/// Expands a word to exactly one string: no splitting and no globbing. Used
/// for redirection targets.
pub fn single(env: &Env, word: &Word) -> Bytes {
    join(env, tilde(env, word, false))
}

/// Like `single`, but `~` is also expanded after each `:`, as in `PATH=~/a:~/b`.
pub fn assigned(env: &Env, word: &Word) -> Bytes {
    join(env, tilde(env, word, true))
}

fn join(env: &Env, parts: Vec<Part>) -> Bytes {
    let mut out = Bytes::new();
    for part in parts {
        match part {
            Part::Lit { text, .. } => out.extend(text),
            Part::Param { param, .. } => out.extend(value(env, &param)),
        }
    }
    out
}

fn unquote(field: &[QByte]) -> Bytes {
    field.iter().map(|&(c, _)| c).collect()
}

fn split(env: &Env, word: &Word) -> Vec<Vec<QByte>> {
    let mut out = Fields {
        done: Vec::new(),
        current: None,
    };
    for part in tilde(env, word, false) {
        match part {
            Part::Lit { text, quoted } => out.push(&text, quoted),
            // Each positional parameter starts a new field. Quoted, `"$@"`
            // keeps them whole, and unquoted they are split further.
            Part::Param {
                param: Param::All { star },
                quoted,
            } if !(star && quoted) => {
                for (i, arg) in env.args.iter().skip(1).enumerate() {
                    if i > 0 {
                        out.finish();
                    }
                    if quoted {
                        out.push(arg, true);
                    } else {
                        out.split(arg, ifs(env));
                    }
                }
            }
            Part::Param {
                param,
                quoted: true,
            } => out.push(&value(env, &param), true),
            Part::Param { param, .. } => out.split(&value(env, &param), ifs(env)),
        }
    }
    out.finish();
    out.done
}

struct Fields {
    done: Vec<Vec<QByte>>,
    /// `None` until something starts a field, so that an unquoted empty
    /// variable gives no argument while `""` gives an empty one.
    current: Option<Vec<QByte>>,
}

impl Fields {
    fn push(&mut self, text: &[u8], quoted: bool) {
        let field = self.current.get_or_insert_default();
        field.extend(text.iter().map(|&c| (c, quoted)));
    }

    fn finish(&mut self) {
        self.done.extend(self.current.take());
    }

    /// Splits at the characters in `ifs`. A run of blanks counts as one
    /// separator. Any other character always ends a field, even an empty one,
    /// and takes the blanks around it with it.
    fn split(&mut self, text: &[u8], ifs: &[u8]) {
        let mut after_blank = false;
        for &c in text {
            if !ifs.contains(&c) {
                self.push(&[c], false);
                after_blank = false;
            } else if matches!(c, b' ' | b'\t' | b'\n') {
                after_blank |= self.current.is_some();
                self.finish();
            } else {
                if !after_blank {
                    self.current.get_or_insert_default();
                }
                self.finish();
                after_blank = false;
            }
        }
    }
}

fn ifs(env: &Env) -> &[u8] {
    env.get(b"IFS").unwrap_or(DEFAULT_IFS)
}

fn value(env: &Env, param: &Param) -> Bytes {
    match param {
        Param::Var(name) => env.get(name).unwrap_or_default().to_vec(),
        Param::Positional(n) => env.args.get(*n).cloned().unwrap_or_default(),
        Param::Status => env.status.to_string().into(),
        Param::Pid => env.pid.to_string().into(),
        Param::LastBackground => env
            .last_background
            .map(|p| p.to_string().into())
            .unwrap_or_default(),
        Param::Count => env.args.len().saturating_sub(1).to_string().into(),
        Param::All { star } => {
            let separator = if *star {
                ifs(env).get(..1)
            } else {
                Some(b" ".as_slice())
            };
            let args = env.args.get(1..).unwrap_or_default();
            args.join(separator.unwrap_or_default())
        }
    }
}

/// The directory that `~` or `~name` stands for.
fn home(env: &Env, name: &[u8]) -> Option<Bytes> {
    if name.is_empty() {
        return env.get(b"HOME").map(<[u8]>::to_vec);
    }
    let name = std::str::from_utf8(name).ok()?;
    let user = nix::unistd::User::from_name(name).ok()??;
    Some(user.dir.into_os_string().into_vec())
}

/// Replaces each unquoted `~` or `~name` that stands for a home directory: at
/// the start of the word (or after a `:` in an assignment), and followed by `/`
/// or the end. If there is no such directory it stays as it is.
fn tilde(env: &Env, word: &Word, assignment: bool) -> Vec<Part> {
    let ends = |c: u8| c == b'/' || (assignment && c == b':');
    let mut out = Vec::new();
    let mut at_start = true;
    for (i, part) in word.0.iter().enumerate() {
        let Part::Lit {
            text,
            quoted: false,
        } = part
        else {
            out.push(part.clone());
            at_start = false;
            continue;
        };
        let mut plain = Bytes::new();
        let mut rest = text.as_slice();
        while let Some((&c, after)) = rest.split_first() {
            rest = after;
            if at_start && c == b'~' {
                let end = after.iter().position(|&c| ends(c));
                // Quoted text or a parameter may follow, as in `~"a"`.
                let whole = end.is_some() || i + 1 == word.0.len();
                let (name, tail) = after.split_at(end.unwrap_or(after.len()));
                if let Some(home) = home(env, name).filter(|_| whole) {
                    let text = std::mem::take(&mut plain);
                    out.push(Part::Lit {
                        text,
                        quoted: false,
                    });
                    out.push(Part::Lit {
                        text: home,
                        quoted: true, // the result is not split or globbed
                    });
                    rest = tail;
                    at_start = false;
                    continue;
                }
            }
            plain.push(c);
            at_start = assignment && c == b':';
        }
        out.push(Part::Lit {
            text: plain,
            quoted: false,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Vec<String> {
        let mut env = Env::from_process(vec!["sh".into(), "one".into(), "two words".into()]);
        env.set(b"x", b"a  b".to_vec());
        env.set(b"e", Bytes::new());
        env.set(b"star", b"*".to_vec());
        env.set(b"HOME", b"/home/me".to_vec());
        env.status = 7;
        let items = crate::parser::parse(format!("cmd {src}").as_bytes()).unwrap();
        fields(&env, &items[0].list.first.commands[0].words[1..])
            .into_iter()
            .map(|f| String::from_utf8(f).unwrap())
            .collect()
    }

    #[test]
    fn unquoted_values_are_split_and_quoted_values_are_not() {
        assert_eq!(run("$x"), ["a", "b"]);
        assert_eq!(run("\"$x\""), ["a  b"]);
        assert_eq!(run("1$x'2'"), ["1a", "b2"]);
    }

    #[test]
    fn ifs_rules() {
        let split = |text: &str, ifs: &str| -> Vec<String> {
            let mut f = Fields {
                done: Vec::new(),
                current: None,
            };
            f.split(text.as_bytes(), ifs.as_bytes());
            f.finish();
            let fields = f.done.iter().map(|f| unquote(f));
            fields.map(|f| String::from_utf8(f).unwrap()).collect()
        };
        assert_eq!(split("a:b::c", ":"), ["a", "b", "", "c"]);
        assert_eq!(split(":a:", ":"), ["", "a"]);
        assert_eq!(split(" a : b  c ", " :"), ["a", "b", "c"]);
        assert_eq!(split("a: :b", " :"), ["a", "", "b"]);
        assert_eq!(split("a b", ""), ["a b"]);
    }

    #[test]
    fn empty_values() {
        assert!(run("$e $nosuchvar").is_empty());
        assert_eq!(run("\"$e\" ''"), ["", ""]);
        assert_eq!(run("a$e"), ["a"]);
    }

    #[test]
    fn positional_parameters() {
        assert_eq!(run("\"$@\""), ["one", "two words"]);
        assert_eq!(run("$@"), ["one", "two", "words"]);
        assert_eq!(run("\"$*\""), ["one two words"]);
        assert_eq!(run("a\"$@\"b"), ["aone", "two wordsb"]);
        assert_eq!(run("$# $2 $9"), ["2", "two", "words"]);
        assert_eq!(run("$?"), ["7"]);
    }

    #[test]
    fn tilde_only_at_the_start_and_unquoted() {
        assert_eq!(
            run("~ ~/x '~' a~ ~nosuchuser ~'a'"),
            ["/home/me", "/home/me/x", "~", "a~", "~nosuchuser", "~a"]
        );
    }

    #[test]
    fn a_quoted_star_is_not_a_glob() {
        assert_eq!(run("'*' \\* \"$star\""), ["*", "*", "*"]);
    }
}
