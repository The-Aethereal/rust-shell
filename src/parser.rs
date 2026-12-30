//! Recursive-descent parser for the grammar
//!
//! ```text
//! program  = { and_or ( ";" | "&" | newline ) }
//! and_or   = pipeline { ( "&&" | "||" ) pipeline }
//! pipeline = [ "!" ] command { "|" command }
//! command  = { NAME=word | redirection } { word | redirection }
//! ```

use crate::ast::{AndOr, Command, Connector, Item, Part, Pipeline, Redir, RedirKind, Word};
use crate::builtins;
use crate::lexer::{Lexer, SyntaxError, Tok, Token, is_name};
use std::borrow::Cow;

/// Words that begin compound commands in POSIX sh. Rejecting them gives a
/// better message than "if: command not found".
const RESERVED: [&str; 18] = [
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "{",
    "}", "[[", "function", "select", "coproc",
];

/// The lines of a command, until it is complete. Adding a line takes time in
/// proportion to that line, however many came before it.
#[derive(Default)]
pub struct Source {
    lexer: Lexer,
    /// Where the `|`, `&&` or `||` is that the last line ended with. All before
    /// it has been found to be valid.
    open: Option<usize>,
}

impl Source {
    pub fn text(&self) -> &[u8] {
        &self.lexer.src
    }

    /// Adds a line. `SyntaxError::Incomplete` asks for another one.
    pub fn add(&mut self, line: &[u8]) -> Result<Vec<Item>, SyntaxError> {
        self.lexer.add(line)?;
        if let Some(open) = self.open
            && let Err(e) = self.parser(open).rest_of_list()
        {
            return Err(self.note_open(e));
        }
        let result = self.parser(0).program();
        result.map_err(|e| self.note_open(e))
    }

    /// For the end of the input: what can be made of the lines so far.
    pub fn finish(&mut self) -> Result<Vec<Item>, SyntaxError> {
        self.lexer.finish()?;
        self.parser(0).program()
    }

    fn parser(&self, pos: usize) -> Parser<'_> {
        Parser {
            src: &self.lexer.src,
            toks: &self.lexer.toks,
            pos,
        }
    }

    fn note_open(&mut self, error: SyntaxError) -> SyntaxError {
        let last = |t: &Token| t.tok != Tok::Op("\n");
        self.open = self.lexer.toks.iter().rposition(last).filter(|&i| {
            let joins = matches!(self.lexer.toks[i].tok, Tok::Op("|" | "&&" | "||"));
            joins && matches!(error, SyntaxError::Incomplete(_))
        });
        error
    }
}

#[cfg(test)]
pub fn parse(src: &[u8]) -> Result<Vec<Item>, SyntaxError> {
    Source::default().add(src)
}

struct Parser<'a> {
    src: &'a [u8],
    toks: &'a [Token],
    pos: usize,
}

impl Parser<'_> {
    fn program(&mut self) -> Result<Vec<Item>, SyntaxError> {
        let mut items = Vec::new();
        loop {
            self.skip_newlines();
            if self.peek().is_none() {
                return Ok(items);
            }
            let list = self.and_or()?;
            let background = match self.peek() {
                Some(Tok::Op("&")) => true,
                Some(Tok::Op(";" | "\n")) | None => false,
                _ => return Err(self.unexpected()),
            };
            self.pos += 1;
            items.push(Item { list, background });
        }
    }

    /// Checks what follows a `|`, `&&` or `||` at the current position.
    fn rest_of_list(&mut self) -> Result<(), SyntaxError> {
        if self.eat("|") {
            self.continue_after("|")?;
            if self.at_bang() {
                return Err(self.unexpected());
            }
        } else {
            let op = if self.eat("&&") { "&&" } else { "||" };
            self.eat("||");
            self.continue_after(op)?;
        }
        self.program().map(drop)
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos).map(|t| &t.tok)
    }

    fn eat(&mut self, op: &str) -> bool {
        let hit = matches!(self.peek(), Some(Tok::Op(o)) if *o == op);
        self.pos += usize::from(hit);
        hit
    }

    fn skip_newlines(&mut self) {
        while self.eat("\n") {}
    }

    /// The source text of the tokens from `first` up to the current one.
    fn text_since(&self, first: usize) -> String {
        let (Some(a), Some(b)) = (self.toks.get(first), self.toks[..self.pos].last()) else {
            return String::new();
        };
        String::from_utf8_lossy(&self.src[a.start..b.end]).into_owned()
    }

    fn unexpected(&self) -> SyntaxError {
        match self.toks.get(self.pos) {
            Some(Token {
                tok: Tok::Op("\n"), ..
            }) => SyntaxError::Invalid("unexpected end of line".into()),
            Some(Token {
                tok: Tok::Op("(" | ")"),
                ..
            }) => SyntaxError::Invalid("subshells and functions are not supported".into()),
            Some(t) => SyntaxError::Invalid(format!(
                "unexpected `{}`",
                String::from_utf8_lossy(&self.src[t.start..t.end])
            )),
            None => SyntaxError::Incomplete("unexpected end of input".into()),
        }
    }

    /// After `|`, `&&` or `||` the command may continue on the next line.
    fn continue_after(&mut self, op: &str) -> Result<(), SyntaxError> {
        self.skip_newlines();
        if self.peek().is_none() {
            let msg = format!("unexpected end of input after `{op}`");
            return Err(SyntaxError::Incomplete(msg));
        }
        Ok(())
    }

    fn and_or(&mut self) -> Result<AndOr, SyntaxError> {
        let start = self.pos;
        let first = self.pipeline()?;
        let mut rest = Vec::new();
        loop {
            let (op, connector) = if self.eat("&&") {
                ("&&", Connector::And)
            } else if self.eat("||") {
                ("||", Connector::Or)
            } else {
                break;
            };
            self.continue_after(op)?;
            rest.push((connector, self.pipeline()?));
        }
        let text = self.text_since(start);
        Ok(AndOr { first, rest, text })
    }

    fn at_bang(&self) -> bool {
        matches!(self.peek(), Some(Tok::Word(w)) if plain(w) == Some(b"!"))
    }

    fn pipeline(&mut self) -> Result<Pipeline, SyntaxError> {
        let negated = self.at_bang();
        self.pos += usize::from(negated);
        let start = self.pos;
        let mut commands = vec![self.command()?];
        while self.eat("|") {
            self.continue_after("|")?;
            if self.at_bang() {
                return Err(self.unexpected()); // `!` applies to whole pipelines
            }
            commands.push(self.command()?);
        }
        let text = self.text_since(start);
        Ok(Pipeline {
            negated,
            commands,
            text,
        })
    }

    fn command(&mut self) -> Result<Command, SyntaxError> {
        let start = self.pos;
        let mut cmd = Command::default();
        loop {
            match self.peek().cloned() {
                Some(Tok::Word(w)) => {
                    self.pos += 1;
                    if cmd.words.is_empty() {
                        let is_first = self.pos == start + 1;
                        if let Some(assign) = as_assignment(&w) {
                            cmd.assigns.push(assign);
                            continue;
                        }
                        let name = plain(&w).filter(|_| is_first);
                        if let Some(r) = RESERVED.iter().find(|r| name == Some(r.as_bytes())) {
                            return Err(SyntaxError::Invalid(format!("`{r}` is not supported")));
                        }
                        if let Some(name) = literal(&w).filter(|n| builtins::is_missing(n)) {
                            return Err(SyntaxError::Invalid(builtins::refusal(&name)));
                        }
                    }
                    check_braces(&w)?;
                    cmd.words.push(w);
                }
                Some(Tok::IoNumber(n)) => {
                    self.pos += 1;
                    let redir = self.redirection(Some(n))?;
                    cmd.redirs.push(redir);
                }
                Some(Tok::Op("<" | ">" | ">>" | ">|" | "<&" | ">&")) => {
                    let redir = self.redirection(None)?;
                    cmd.redirs.push(redir);
                }
                _ => break,
            }
        }
        if self.pos == start {
            return Err(self.unexpected());
        }
        cmd.text = self.text_since(start);
        Ok(cmd)
    }

    fn redirection(&mut self, fd: Option<i32>) -> Result<Redir, SyntaxError> {
        let (default_fd, kind) = match self.peek() {
            Some(Tok::Op("<")) => (0, RedirKind::Read),
            Some(Tok::Op(">" | ">|")) => (1, RedirKind::Write),
            Some(Tok::Op(">>")) => (1, RedirKind::Append),
            Some(Tok::Op("<&")) => (0, RedirKind::Dup),
            Some(Tok::Op(">&")) => (1, RedirKind::Dup),
            _ => return Err(self.unexpected()),
        };
        self.pos += 1;
        let Some(Tok::Word(target)) = self.peek().cloned() else {
            // A file name cannot be on the next line, so this is never merely
            // incomplete.
            return Err(SyntaxError::Invalid(
                "expected a file name after a redirection".into(),
            ));
        };
        self.pos += 1;
        check_braces(&target)?;
        Ok(Redir {
            fd: fd.unwrap_or(default_fd),
            kind,
            target,
        })
    }
}

/// The text of a word that is one unquoted literal.
pub fn plain(w: &Word) -> Option<&[u8]> {
    match w.0.as_slice() {
        [
            Part::Lit {
                text,
                quoted: false,
            },
        ] => Some(text),
        _ => None,
    }
}

/// The text of a word that needs no expansion, quoted or not.
fn literal(w: &Word) -> Option<Cow<'_, [u8]>> {
    fn text(part: &Part) -> Option<&[u8]> {
        match part {
            Part::Lit { text, .. } => Some(text),
            Part::Param { .. } => None,
        }
    }
    if let [only] = w.0.as_slice() {
        return text(only).map(Cow::Borrowed); // by far the most common
    }
    let parts: Option<Vec<&[u8]>> = w.0.iter().map(text).collect();
    parts.map(|p| p.concat().into())
}

/// Refuses a word in which bash would expand braces, as in `a{b,c}` or `{1..3}`.
/// sh takes them as they are, but someone who types them expects more. `{}` and
/// `HEAD@{1}` mean the same everywhere.
fn check_braces(w: &Word) -> Result<(), SyntaxError> {
    /// What is known about a `{` that is still open.
    #[derive(Default)]
    struct Brace {
        comma: bool,
        inside: Vec<u8>,
        /// How many parts before it were quoted or parameters.
        special: usize,
    }
    let mut open: Vec<Brace> = Vec::new();
    let mut special = 0;
    for part in &w.0 {
        let Part::Lit {
            text,
            quoted: false,
        } = part
        else {
            special += 1;
            continue;
        };
        for &c in text {
            if c == b'}'
                && let Some(b) = open.pop()
                && (b.comma || (b.special == special && is_range(&b.inside)))
            {
                let msg = "brace expansion is not supported (quote the `{`)";
                return Err(SyntaxError::Invalid(msg.into()));
            }
            if let Some(b) = open.last_mut() {
                b.comma |= c == b',';
                b.inside.push(c);
            }
            if c == b'{' {
                open.push(Brace {
                    special,
                    ..Brace::default()
                });
            }
        }
    }
    Ok(())
}

/// `1..3`, `a..z` or `1..9..2`.
fn is_range(text: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(text) else {
        return false;
    };
    let number = |s: &str| s.parse::<i64>().is_ok();
    let letter = |s: &str| s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic();
    let parts: Vec<&str> = text.split("..").collect();
    let ends = |a, b| (number(a) && number(b)) || (letter(a) && letter(b));
    match parts.as_slice() {
        [a, b] => ends(a, b),
        [a, b, step] => ends(a, b) && number(step),
        _ => false,
    }
}

/// Splits `NAME=value`, where the name and `=` must be unquoted.
pub fn as_assignment(w: &Word) -> Option<(Vec<u8>, Word)> {
    let Some(Part::Lit {
        text,
        quoted: false,
    }) = w.0.first()
    else {
        return None;
    };
    let eq = text.iter().position(|&c| c == b'=')?;
    if !is_name(&text[..eq]) {
        return None;
    }
    let mut value = w.0.clone();
    value[0] = Part::Lit {
        text: text[eq + 1..].to_vec(),
        quoted: false,
    };
    Some((text[..eq].to_vec(), Word(value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(src: &str) -> AndOr {
        let mut items = parse(src.as_bytes()).unwrap();
        assert_eq!(items.len(), 1, "{src}");
        items.remove(0).list
    }

    #[test]
    fn pipelines_keep_their_source_text() {
        let p = one("ls  -l | wc >out ;").first;
        assert_eq!(p.text, "ls  -l | wc >out");
        assert_eq!(p.commands[0].text, "ls  -l");
        assert_eq!(p.commands[1].text, "wc >out");
    }

    #[test]
    fn and_or_lists_are_flat_and_ordered() {
        let l = one("a && b || c");
        let ops: Vec<Connector> = l.rest.iter().map(|(c, _)| *c).collect();
        assert_eq!(ops, [Connector::And, Connector::Or]);
    }

    #[test]
    fn terminators() {
        let items = parse(b"a & b; c\nd").unwrap();
        let bg: Vec<bool> = items.iter().map(|i| i.background).collect();
        assert_eq!(bg, [true, false, false, false]);
    }

    #[test]
    fn redirections_can_go_anywhere() {
        let c = one(">out x=1 cmd 2>&1 arg <in").first.commands.remove(0);
        assert_eq!(c.words.len(), 2);
        assert_eq!(c.assigns.len(), 1);
        let kinds: Vec<_> = c.redirs.iter().map(|r| (r.fd, r.kind)).collect();
        assert_eq!(
            kinds,
            [
                (1, RedirKind::Write),
                (2, RedirKind::Dup),
                (0, RedirKind::Read)
            ]
        );
    }

    #[test]
    fn assignments_need_an_unquoted_name_before_any_word() {
        assert_eq!(one("a=1 b=2").first.commands[0].assigns.len(), 2);
        assert_eq!(one("echo a=1").first.commands[0].assigns.len(), 0);
        assert_eq!(one("'a'=1").first.commands[0].assigns.len(), 0);
        assert_eq!(one("1a=1").first.commands[0].assigns.len(), 0);
    }

    #[test]
    fn braces_that_bash_would_not_expand_are_plain_text() {
        for src in [
            "a {}",
            "a HEAD@{1}",
            "a {b}",
            "a '{b,c}'",
            "a \\{b,c}",
            "a {b','c}",
            "a b,c",
            "a }b,c{",
            "a {1.3}",
            "a {foo..bar}",
            "a {1..'3'}",
            "a {1..$x}",
            "a {1..b}",
            "a {b,c",
            "a {{b}}",
            "x={a,b}",
            "x={1..3} a",
        ] {
            one(src);
        }
    }

    #[test]
    fn errors() {
        for src in [
            "| ls",
            "ls | | head",
            "a ;; b",
            "&& a",
            "a && ; b",
            "a >",
            "a > | b",
            "a >\nb",
            "; a",
            "if true",
            "(a)",
            "a | ! b",
            "f() a",
            "set -e",
            "echo a; x=1 >f 'se't -e",
            "true || read x",
            "a {b,c}",
            "a b{,c}d",
            "a {1..3}",
            "a {a..z..2}",
            "a {$x,'b'}",
            "a {b}{c,d}",
            "a {{b},c}",
            "a {b,{c}}",
            "a {b,c{d}e}",
            "a >{b,c}",
            "export x={a,b}",
        ] {
            assert!(
                matches!(parse(src.as_bytes()), Err(SyntaxError::Invalid(_))),
                "{src}: {:?}",
                parse(src.as_bytes())
            );
        }
        for src in ["ls |", "ls |\n", "a &&", "a ||\n\n", "!"] {
            assert!(
                matches!(parse(src.as_bytes()), Err(SyntaxError::Incomplete(_))),
                "{src}"
            );
        }
    }
}
