//! Turns input bytes into tokens. Quotes and escapes are resolved here;
//! parameters are only recognised, and are expanded later.

use crate::ast::{Bytes, Param, Part, Word};

#[derive(Debug, Clone, PartialEq)]
pub enum SyntaxError {
    /// More input could still make this valid, so an interactive shell asks
    /// for another line. At end of input it is an ordinary error.
    Incomplete(String),
    Invalid(String),
}

impl std::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (SyntaxError::Incomplete(msg) | SyntaxError::Invalid(msg)) = self;
        write!(f, "syntax error: {msg}")
    }
}

fn invalid<T>(msg: impl Into<String>) -> Result<T, SyntaxError> {
    Err(SyntaxError::Invalid(msg.into()))
}

fn incomplete<T>(msg: &str) -> Result<T, SyntaxError> {
    Err(SyntaxError::Incomplete(msg.into()))
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tok {
    Word(Word),
    /// The digit in `2>file`.
    IoNumber(i32),
    /// An operator, or `"\n"`.
    Op(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub tok: Tok,
    /// Byte range in the source.
    pub start: usize,
    pub end: usize,
}

// Longest first, so that `&&` is not read as two `&`.
const OPERATORS: [&str; 20] = [
    "<<", "<>", "<(", ">(", "&>", "&&", "||", ">>", ">&", "<&", ">|", ";;", "|", "&", ";", "<",
    ">", "\n", "(", ")",
];

pub fn lex(src: &[u8]) -> Result<Vec<Token>, SyntaxError> {
    if src.contains(&0) {
        return invalid("input contains a NUL byte");
    }
    let mut lx = Lexer {
        src,
        pos: 0,
        joins_next_line: false,
    };
    let mut out = Vec::new();
    loop {
        lx.skip_blanks();
        let start = lx.pos;
        let Some(c) = lx.peek() else {
            if lx.joins_next_line {
                return incomplete("unexpected end of input after `\\`");
            }
            return Ok(out);
        };
        let tok = if let Some(op) = lx.operator() {
            match op {
                "<<" => return invalid("here-documents (`<<`) are not supported"),
                "<>" => return invalid("`<>` is not supported"),
                "<(" | ">(" => return invalid("process substitution is not supported"),
                // To sh this is `&` and then `>`, which is never what is meant.
                "&>" => return invalid("`&>` is not supported (use `>file 2>&1`)"),
                op => Tok::Op(op),
            }
        } else if let Some(n) = lx.io_number(c) {
            Tok::IoNumber(n)
        } else {
            Tok::Word(lx.word()?)
        };
        out.push(Token {
            tok,
            start,
            end: lx.pos,
        });
    }
}

struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    /// The input ends in an escaped newline, so the next line belongs to it.
    /// The last bytes alone cannot tell: in `\\` the second backslash is
    /// itself escaped, and in a comment a backslash means nothing.
    joins_next_line: bool,
}

impl Lexer<'_> {
    /// The current character. An escaped newline joins two lines, anywhere but
    /// in single quotes, and is skipped here so that no caller ever sees it.
    fn peek(&mut self) -> Option<u8> {
        while self.src[self.pos..].starts_with(b"\\\n") {
            self.pos += 2;
            self.joins_next_line = self.pos == self.src.len();
        }
        self.src.get(self.pos).copied()
    }

    fn eat_while(&mut self, pred: impl Fn(u8) -> bool) -> Bytes {
        let mut out = Bytes::new();
        while let Some(c) = self.peek().filter(|&c| pred(c)) {
            out.push(c);
            self.pos += 1;
        }
        out
    }

    /// Takes the operator at the current position, if there is one.
    fn operator(&mut self) -> Option<&'static str> {
        let start = self.pos;
        for op in OPERATORS {
            let hit = op.bytes().all(|c| {
                let same = self.peek() == Some(c);
                self.pos += usize::from(same);
                same
            });
            if hit {
                return Some(op);
            }
            self.pos = start;
        }
        None
    }

    /// Takes a digit that is directly followed by `<` or `>`.
    fn io_number(&mut self, c: u8) -> Option<i32> {
        let start = self.pos;
        if c.is_ascii_digit() {
            self.pos += 1;
            if matches!(self.peek(), Some(b'<' | b'>')) {
                return Some(i32::from(c - b'0'));
            }
            self.pos = start;
        }
        None
    }

    /// Skips blanks and comments between tokens.
    fn skip_blanks(&mut self) {
        self.eat_while(|c| c == b' ' || c == b'\t');
        if self.peek() == Some(b'#') {
            // Not through `peek`: a backslash does not continue a comment.
            let rest = &self.src[self.pos..];
            self.pos += rest.iter().take_while(|&&c| c != b'\n').count();
        }
    }

    fn word(&mut self) -> Result<Word, SyntaxError> {
        let mut w = WordBuilder::default();
        while let Some(c) = self.peek() {
            match c {
                b' ' | b'\t' | b'\n' | b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')' => break,
                b'\'' => {
                    self.pos += 1;
                    let rest = &self.src[self.pos..];
                    let Some(len) = rest.iter().position(|&c| c == b'\'') else {
                        return incomplete("unclosed single quote");
                    };
                    w.lit(&rest[..len], true);
                    self.pos += len + 1;
                }
                b'"' => {
                    self.pos += 1;
                    self.double_quoted(&mut w)?;
                }
                b'\\' => {
                    self.pos += 1;
                    // The very next byte, which cannot be a newline.
                    let c = self.src.get(self.pos).copied();
                    self.pos += usize::from(c.is_some());
                    w.lit(&[c.unwrap_or(b'\\')], true);
                }
                b'$' => self.dollar(&mut w, false)?,
                b'`' => return invalid("command substitution is not supported"),
                c => {
                    self.pos += 1;
                    w.lit(&[c], false);
                }
            }
        }
        if has_braces(&w.0) {
            return invalid("brace expansion is not supported (quote the `{`)");
        }
        Ok(Word(w.0))
    }

    fn double_quoted(&mut self, w: &mut WordBuilder) -> Result<(), SyntaxError> {
        let parts = w.0.len();
        loop {
            match self.peek() {
                None => return incomplete("unclosed double quote"),
                Some(b'"') => {
                    self.pos += 1;
                    if w.0.len() == parts {
                        w.lit(b"", true); // `""` is an empty argument, not none
                    }
                    return Ok(());
                }
                Some(b'\\') => {
                    self.pos += 1;
                    match self.src.get(self.pos).copied() {
                        Some(c @ (b'$' | b'`' | b'"' | b'\\')) => {
                            self.pos += 1;
                            w.lit(&[c], true);
                        }
                        // Before any other character the backslash is literal.
                        _ => w.lit(b"\\", true),
                    }
                }
                Some(b'$') => self.dollar(w, true)?,
                Some(b'`') => return invalid("command substitution is not supported"),
                Some(c) => {
                    self.pos += 1;
                    w.lit(&[c], true);
                }
            }
        }
    }

    /// Reads what follows a `$`. A `$` that starts no parameter is literal.
    fn dollar(&mut self, w: &mut WordBuilder, quoted: bool) -> Result<(), SyntaxError> {
        self.pos += 1;
        let param = match self.peek() {
            Some(b'(') => return invalid("command substitution and arithmetic are not supported"),
            Some(b'[') => return invalid("arithmetic (`$[`) is not supported"),
            Some(b'-') => return invalid("`$-` is not supported"),
            Some(b'\'' | b'"') if !quoted => return invalid("`$'...'` is not supported"),
            Some(b'{') => {
                self.pos += 1;
                let body = self.eat_while(|c| c != b'}');
                if self.peek().is_none() {
                    return incomplete("unclosed `${`");
                }
                self.pos += 1;
                match braced_param(&body) {
                    Some(p) => p,
                    None => {
                        return invalid(format!(
                            "`${{{}}}`: only `${{name}}` is supported",
                            String::from_utf8_lossy(&body)
                        ));
                    }
                }
            }
            Some(c) if is_name_start(c) => Param::Var(self.eat_while(is_name_char)),
            Some(c) => match special_param(c) {
                Some(p) => {
                    self.pos += 1;
                    p
                }
                None => {
                    w.lit(b"$", quoted);
                    return Ok(());
                }
            },
            None => {
                w.lit(b"$", quoted);
                return Ok(());
            }
        };
        w.0.push(Part::Param { param, quoted });
        Ok(())
    }
}

/// Whether bash would expand braces in this word, as in `a{b,c}` or `{1..3}`.
/// sh takes them as they are, but someone who types them expects more. `{}` and
/// `HEAD@{1}` mean the same everywhere.
fn has_braces(parts: &[Part]) -> bool {
    let mut open = false;
    let mut list = false;
    let mut last = 0;
    for part in parts {
        let Part::Lit {
            text,
            quoted: false,
        } = part
        else {
            last = 0;
            continue;
        };
        for &c in text {
            match c {
                b'{' => (open, list) = (true, false),
                b',' => list |= open,
                b'.' => list |= open && last == b'.',
                b'}' if list => return true,
                b'}' => open = false,
                _ => {}
            }
            last = c;
        }
    }
    false
}

fn special_param(c: u8) -> Option<Param> {
    Some(match c {
        b'?' => Param::Status,
        b'$' => Param::Pid,
        b'!' => Param::LastBackground,
        b'#' => Param::Count,
        b'@' => Param::All { star: false },
        b'*' => Param::All { star: true },
        b'0'..=b'9' => Param::Positional(usize::from(c - b'0')),
        _ => return None,
    })
}

fn braced_param(body: &[u8]) -> Option<Param> {
    if is_name(body) {
        return Some(Param::Var(body.to_vec()));
    }
    if !body.is_empty() && body.iter().all(u8::is_ascii_digit) {
        let digits = std::str::from_utf8(body).ok()?;
        return digits.parse().ok().map(Param::Positional);
    }
    match body {
        [c] => special_param(*c),
        _ => None,
    }
}

fn is_name_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Whether `s` is a valid variable name.
pub fn is_name(s: &[u8]) -> bool {
    s.first().is_some_and(|&c| is_name_start(c)) && s.iter().all(|&c| is_name_char(c))
}

/// Collects word parts, merging neighbouring literals with equal quoting.
#[derive(Default)]
struct WordBuilder(Vec<Part>);

impl WordBuilder {
    fn lit(&mut self, s: &[u8], quoted: bool) {
        if let Some(Part::Lit { text, quoted: q }) = self.0.last_mut()
            && *q == quoted
        {
            text.extend_from_slice(s);
            return;
        }
        let text: Bytes = s.to_vec();
        self.0.push(Part::Lit { text, quoted });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(s: &str, quoted: bool) -> Part {
        Part::Lit {
            text: s.into(),
            quoted,
        }
    }

    fn toks(src: &str) -> Vec<Tok> {
        lex(src.as_bytes())
            .unwrap()
            .into_iter()
            .map(|t| t.tok)
            .collect()
    }

    fn word(src: &str) -> Vec<Part> {
        match toks(src).as_slice() {
            [Tok::Word(w)] => w.0.clone(),
            other => panic!("expected one word, got {other:?}"),
        }
    }

    #[test]
    fn operators_use_the_longest_match() {
        let ops: Vec<Tok> = ["&&", "&", "||", "|", ">>", ">", ">&", "<&", ";"]
            .map(Tok::Op)
            .into();
        assert_eq!(toks("&& & || | >> > >& <& ;"), ops);
    }

    #[test]
    fn a_digit_is_an_io_number_only_next_to_a_redirection() {
        assert_eq!(toks("2>x")[0], Tok::IoNumber(2));
        assert!(matches!(toks("2 >x")[0], Tok::Word(_)));
        assert!(matches!(toks("a2>x")[0], Tok::Word(_)));
    }

    #[test]
    fn quoting_is_kept_per_part() {
        assert_eq!(
            word(r#"a"b c"'d'"#),
            vec![lit("a", false), lit("b cd", true)]
        );
        assert_eq!(word("''"), vec![lit("", true)]);
        assert_eq!(word(r"\*"), vec![lit("*", true)]);
    }

    #[test]
    fn backslash_in_double_quotes_only_escapes_special_characters() {
        assert_eq!(word(r#""\$ \n \"""#), vec![lit(r#"$ \n ""#, true)]);
    }

    #[test]
    fn parameters() {
        let var = |n: &str, quoted| Part::Param {
            param: Param::Var(n.into()),
            quoted,
        };
        assert_eq!(word("$a-${b}c")[0], var("a", false));
        assert_eq!(word("$a-${b}c")[2], var("b", false));
        assert_eq!(word("\"$a\""), vec![var("a", true)]);
        assert_eq!(word("$"), vec![lit("$", false)]);
        assert_eq!(word("a$%"), vec![lit("a$%", false)]);
    }

    #[test]
    fn comments_and_continuations() {
        assert_eq!(toks("a # b | c").len(), 1);
        assert_eq!(word("a#b"), vec![lit("a#b", false)]);
        assert_eq!(word("a\\\nb"), vec![lit("ab", false)]);
        assert_eq!(word("'a\\\nb'"), vec![lit("a\\\nb", true)]);
        assert_eq!(toks("a &\\\n& b 2\\\n> c"), toks("a && b 2> c"));
        assert_eq!(word("$a\\\nb${c\\\n}"), word("$ab${c}"));
    }

    #[test]
    fn unfinished_input_is_told_apart_from_bad_input() {
        for src in [
            "'a",
            "\"a",
            "\"a\\",
            "${a",
            "a \\\n",
            "a\\\\\\\n",
            "a >\\\n",
            "a # b\n\\\n",
        ] {
            assert!(
                matches!(lex(src.as_bytes()), Err(SyntaxError::Incomplete(_))),
                "{src}"
            );
        }
        // An escaped backslash, or one in a comment, joins nothing.
        for src in ["a\\\\\n", "a # b \\\n", "'a\\'\n", "# \\\\\\\n"] {
            assert!(lex(src.as_bytes()).is_ok(), "{src}");
        }
        for src in [
            "a << b", "$(ls)", "`ls`", "${a:-b}", "a\0b", "$-", "$[1]", "$'a'", "a$\"b\"", "a &>b",
            "a <(b)", "{a,b}", "a{,b}c", "{1..3}", "{$x,'b'}", "{a}{b,c}",
        ] {
            assert!(
                matches!(lex(src.as_bytes()), Err(SyntaxError::Invalid(_))),
                "{src}"
            );
        }
    }

    #[test]
    fn braces_that_expand_to_nothing_else_are_plain_text() {
        for src in [
            "{}", "HEAD@{1}", "{a}", "'{a,b}'", "\\{a,b}", "{a','b}", "a,b", "}a,b{", "{1.3}",
            "\"$'\"",
        ] {
            assert_eq!(toks(src).len(), 1, "{src}");
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        // A small deterministic fuzz over the characters the lexer cares about.
        let alphabet = b" \t\n|&;<>()'\"\\$`{}#!?*[]~=a1\xff\xc3";
        let mut seed: u32 = 1;
        for _ in 0..20_000 {
            let src: Vec<u8> = (0..12)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    alphabet[(seed >> 16) as usize % alphabet.len()]
                })
                .collect();
            let _ = crate::parser::parse(&src);
        }
    }
}
