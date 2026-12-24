//! Word expansion, in the order POSIX gives: tilde, parameters, field
//! splitting, pathname expansion. Quote removal has already happened in the
//! lexer, which marks each part as quoted or not.

use crate::ast::{Bytes, Param, Part, Word};
use crate::env::Env;
use crate::glob;

/// A byte and whether it was quoted. Quoted bytes are never glob characters.
pub type QByte = (u8, bool);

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
/// for assignments and redirection targets.
pub fn single(env: &Env, word: &Word) -> Bytes {
    let mut out = Bytes::new();
    for part in tilde(env, word).0 {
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
    let mut done = Vec::new();
    // `None` means no field has been started, so an unquoted empty variable
    // produces no argument while `""` produces an empty one.
    let mut current: Option<Vec<QByte>> = None;
    for part in tilde(env, word).0 {
        match part {
            Part::Lit { text, quoted } => {
                let field = current.get_or_insert_default();
                field.extend(text.iter().map(|&c| (c, quoted)));
            }
            // `"$@"` keeps every positional parameter as its own field.
            Part::Param {
                param: Param::All { star: false },
                quoted: true,
            } => {
                for (i, arg) in env.args.iter().skip(1).enumerate() {
                    if i > 0 {
                        done.extend(current.take());
                    }
                    let field = current.get_or_insert_default();
                    field.extend(arg.iter().map(|&c| (c, true)));
                }
            }
            Part::Param {
                param,
                quoted: true,
            } => {
                let field = current.get_or_insert_default();
                field.extend(value(env, &param).iter().map(|&c| (c, true)));
            }
            Part::Param {
                param,
                quoted: false,
            } => {
                for c in value(env, &param) {
                    if matches!(c, b' ' | b'\t' | b'\n') {
                        done.extend(current.take());
                    } else {
                        current.get_or_insert_default().push((c, false));
                    }
                }
            }
        }
    }
    done.extend(current);
    done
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
        Param::All { .. } => env.args.get(1..).unwrap_or_default().join(&b' '),
    }
}

/// Replaces a leading unquoted `~` or `~/` with `$HOME`.
fn tilde(env: &Env, word: &Word) -> Word {
    let mut parts = word.0.clone();
    if let Some(Part::Lit {
        text,
        quoted: false,
    }) = parts.first()
        && text.first() == Some(&b'~')
        && (text.get(1) == Some(&b'/') || (text.len() == 1 && parts.len() == 1))
        && let Some(home) = env.get(b"HOME")
    {
        let rest = text[1..].to_vec();
        let home = Part::Lit {
            text: home.to_vec(),
            quoted: true, // the result is not split or globbed
        };
        parts[0] = Part::Lit {
            text: rest,
            quoted: false,
        };
        parts.insert(0, home);
    }
    Word(parts)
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
            run("~ ~/x '~' a~ ~root"),
            ["/home/me", "/home/me/x", "~", "a~", "~root"]
        );
    }

    #[test]
    fn a_quoted_star_is_not_a_glob() {
        assert_eq!(run("'*' \\* \"$star\""), ["*", "*", "*"]);
    }
}
