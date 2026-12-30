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
const OPERATORS: [&str; 21] = [
    "<<", "<>", "<(", ">(", "&>>", "&>", "&&", "||", ">>", ">&", "<&", ">|", ";;", "|", "&", ";",
    "<", ">", "\n", "(", ")",
];

/// Holds the source of one command and turns it into tokens.
///
/// A command can span many lines, and the shell must know after each one whether
/// it is complete. So the lexer keeps its state, down to the open quote, and goes
/// on from there when a line is added, instead of starting over.
#[derive(Default)]
pub struct Lexer {
    pub src: Bytes,
    pub toks: Vec<Token>,
    pos: usize,
    /// The word at the end of the source, if it is not finished yet.
    word: Option<PartialWord>,
    /// The source ends in an escaped newline, so the next line belongs to it.
    /// The last bytes alone cannot tell: in `\\` the second backslash is
    /// itself escaped, and in a comment a backslash means nothing.
    joins_next_line: bool,
    /// There is no next line.
    at_end: bool,
    /// A `${` whose body has a newline. It can only be refused, but not before
    /// its end is known, or the lines after it would run as commands.
    bad_brace: Option<BadBrace>,
}

struct BadBrace {
    start: usize,
    /// How far its `}` has been looked for, and how many are missing.
    from: usize,
    depth: usize,
}

#[derive(Default)]
struct PartialWord {
    start: usize,
    text: WordBuilder,
    quote: Quote,
}

#[derive(Default, Clone, Copy)]
enum Quote {
    #[default]
    None,
    Single,
    /// Holds how many parts the word had before the quote.
    Double(usize),
}

impl Lexer {
    /// Adds a line, or anything that ends where a line does, and reads it. The
    /// tokens are only complete if the result is `Ok`.
    pub fn add(&mut self, line: &[u8]) -> Result<(), SyntaxError> {
        if line.contains(&0) {
            return invalid("input contains a NUL byte");
        }
        self.src.extend_from_slice(line);
        self.joins_next_line = false;
        self.run()?;
        if self.joins_next_line {
            return incomplete("unexpected end of input after `\\`");
        }
        Ok(())
    }

    /// Reads what is left when there are no more lines: an escaped newline at
    /// the very end continues nothing.
    pub fn finish(&mut self) -> Result<(), SyntaxError> {
        self.joins_next_line = false;
        self.at_end = true;
        self.run()
    }

    fn run(&mut self) -> Result<(), SyntaxError> {
        if self.bad_brace.is_some() {
            return self.refuse_brace();
        }
        loop {
            if self.word.is_none() {
                self.skip_blanks();
                let start = self.pos;
                let Some(c) = self.peek() else {
                    return Ok(());
                };
                let tok = if let Some(op) = self.operator() {
                    match op {
                        "<<" => return invalid("here-documents (`<<`) are not supported"),
                        "<>" => return invalid("`<>` is not supported"),
                        "<(" | ">(" => return invalid("process substitution is not supported"),
                        "&>>" => {
                            return invalid("`&>>` is not supported (use `>>file 2>&1`)");
                        }
                        // To sh this is `&` and then `>`, which is never what is
                        // meant.
                        "&>" => return invalid("`&>` is not supported (use `>file 2>&1`)"),
                        op => Some(Tok::Op(op)),
                    }
                } else {
                    self.io_number(c).map(Tok::IoNumber)
                };
                if self.joins_next_line {
                    // The next line may turn `&` into `&&`.
                    self.pos = start;
                    return Ok(());
                }
                if let Some(tok) = tok {
                    let end = self.pos;
                    let newline = Tok::Op("\n");
                    if tok == newline && self.toks.last().is_some_and(|t| t.tok == newline) {
                        continue; // one is enough for any number of blank lines
                    }
                    self.toks.push(Token { tok, start, end });
                    continue;
                }
                self.word = Some(PartialWord {
                    start,
                    ..PartialWord::default()
                });
            }
            let Some(mut word) = self.word.take() else {
                continue;
            };
            let result = self.read_word(&mut word);
            if result.is_err() || self.joins_next_line {
                self.word = Some(word);
                return result;
            }
            self.toks.push(Token {
                tok: Tok::Word(Word(word.text.0)),
                start: word.start,
                end: self.pos,
            });
        }
    }

    /// The current character. An escaped newline joins two lines, anywhere but
    /// in single quotes, and is skipped here so that no caller ever sees it.
    fn peek(&mut self) -> Option<u8> {
        while self.src[self.pos..].starts_with(b"\\\n") {
            self.pos += 2;
            self.joins_next_line = self.pos == self.src.len() && !self.at_end;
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

    /// Reads up to the end of the word or of the source.
    fn read_word(&mut self, word: &mut PartialWord) -> Result<(), SyntaxError> {
        let PartialWord { text: w, quote, .. } = word;
        loop {
            match *quote {
                Quote::None => {}
                Quote::Single => {
                    let rest = &self.src[self.pos..];
                    let end = rest.iter().position(|&c| c == b'\'');
                    let len = end.unwrap_or(rest.len());
                    w.lit(&rest[..len], true);
                    self.pos += len;
                    if end.is_none() {
                        return incomplete("unclosed single quote");
                    }
                    self.pos += 1;
                    *quote = Quote::None;
                }
                Quote::Double(parts) => {
                    self.double_quoted(w)?;
                    if w.0.len() == parts {
                        w.lit(b"", true); // `""` is an empty argument, not none
                    }
                    *quote = Quote::None;
                }
            }
            let Some(c) = self.peek() else {
                return Ok(());
            };
            match c {
                b' ' | b'\t' | b'\n' | b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')' => {
                    return Ok(());
                }
                b'\'' => {
                    self.pos += 1;
                    *quote = Quote::Single;
                }
                b'"' => {
                    self.pos += 1;
                    *quote = Quote::Double(w.0.len());
                }
                b'\\' => {
                    self.pos += 1;
                    // The very next byte, which cannot be a newline.
                    let c = self.src.get(self.pos).copied();
                    self.pos += usize::from(c.is_some());
                    w.lit(&[c.unwrap_or(b'\\')], true);
                }
                b'$' => {
                    self.dollar(w, false)?;
                    if self.joins_next_line {
                        return Ok(());
                    }
                }
                b'`' => return invalid("command substitution is not supported"),
                c => {
                    self.pos += 1;
                    w.lit(&[c], false);
                }
            }
        }
    }

    /// Reads up to and including the closing quote.
    fn double_quoted(&mut self, w: &mut WordBuilder) -> Result<(), SyntaxError> {
        while let Some(c) = self.peek() {
            match c {
                b'"' => {
                    self.pos += 1;
                    return Ok(());
                }
                b'\\' => {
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
                b'$' => {
                    self.dollar(w, true)?;
                    if self.joins_next_line {
                        break;
                    }
                }
                b'`' => return invalid("command substitution is not supported"),
                c => {
                    self.pos += 1;
                    w.lit(&[c], true);
                }
            }
        }
        incomplete("unclosed double quote")
    }

    /// Reads a `$` and what follows. A `$` that starts no parameter is literal.
    /// If the name may go on in the next line, nothing is taken.
    fn dollar(&mut self, w: &mut WordBuilder, quoted: bool) -> Result<(), SyntaxError> {
        let start = self.pos;
        let part = self.parameter(quoted);
        if self.joins_next_line || matches!(part, Err(SyntaxError::Incomplete(_))) {
            self.pos = start;
            return part.map(drop);
        }
        match part? {
            Some(param) => w.0.push(Part::Param { param, quoted }),
            None => w.lit(b"$", quoted),
        }
        Ok(())
    }

    fn refuse_brace(&mut self) -> Result<(), SyntaxError> {
        let Some(brace) = &mut self.bad_brace else {
            return Ok(());
        };
        while let Some(c) = self.src.get(brace.from) {
            brace.from += 1;
            match c {
                b'{' if self.src[..brace.from].ends_with(b"${") => brace.depth += 1,
                b'}' => brace.depth -= 1,
                _ => {}
            }
            if brace.depth == 0 {
                let text = String::from_utf8_lossy(&self.src[brace.start..brace.from]);
                let text = text.replace('\n', " ");
                return invalid(format!("`{text}`: only `${{name}}` is supported"));
            }
        }
        incomplete("unclosed `${`")
    }

    fn parameter(&mut self, quoted: bool) -> Result<Option<Param>, SyntaxError> {
        let start = self.pos;
        self.pos += 1;
        Ok(Some(match self.peek() {
            Some(b'(') => return invalid("command substitution and arithmetic are not supported"),
            Some(b'[') => return invalid("arithmetic (`$[`) is not supported"),
            Some(b'-') => return invalid("`$-` is not supported"),
            Some(b'\'' | b'"') if !quoted => return invalid("`$'...'` is not supported"),
            Some(b'{') => {
                self.pos += 1;
                let body = self.eat_while(|c| c != b'}' && c != b'\n');
                if self.peek() == Some(b'\n') {
                    self.bad_brace = Some(BadBrace {
                        start,
                        from: self.pos,
                        depth: 1,
                    });
                    self.refuse_brace()?;
                }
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
                None => return Ok(None),
            },
            None => return Ok(None),
        }))
    }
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

    fn lex(src: &[u8]) -> Result<Vec<Token>, SyntaxError> {
        let mut lexer = Lexer::default();
        lexer.add(src)?;
        Ok(lexer.toks)
    }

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
            "a <(b)",
        ] {
            assert!(
                matches!(lex(src.as_bytes()), Err(SyntaxError::Invalid(_))),
                "{src}"
            );
        }
    }

    /// A small deterministic fuzz over the characters the lexer cares about.
    /// Nothing may panic, and a command that arrives line by line must give the
    /// same result as all at once. If the input ends before the command does,
    /// escaped newlines at its end must make no difference.
    #[test]
    fn arbitrary_bytes_line_by_line() {
        use crate::parser::{Source, parse};
        let alphabet = b" \t\n\n\n|&;<>()'\"\\\\\\$`{}#!?*[]~=a1\xff\xc3";
        let mut seed: u32 = 1;
        let (mut finished, mut unfinished) = (0, 0);
        for _ in 0..30_000 {
            let mut src: Vec<u8> = (0..14)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    alphabet[(seed >> 16) as usize % alphabet.len()]
                })
                .collect();
            if seed & 0x10000 == 0 {
                src.extend(b"\\\n"); // where most can go wrong
            }
            let mut source = Source::default();
            let mut so_far = Vec::new();
            for line in src.split_inclusive(|&c| c == b'\n') {
                so_far.extend_from_slice(line);
                let result = source.add(line);
                assert_eq!(result, parse(&so_far), "{}", so_far.escape_ascii());
                if !matches!(result, Err(SyntaxError::Incomplete(_))) {
                    finished += usize::from(so_far.len() > line.len());
                    so_far.clear();
                    break; // the shell would start a new command here
                }
            }
            if !so_far.is_empty() {
                let mut text = so_far.as_slice();
                let mut want = parse(text);
                while let Err(SyntaxError::Incomplete(_)) = want
                    && let Some(rest) = text.strip_suffix(b"\\\n")
                {
                    text = rest;
                    want = parse(text);
                }
                // Only the text shown to the user has the escaped newlines.
                let show = |r| format!("{r:?}").replace(r"\\\n", "");
                let last = show(source.finish());
                assert_eq!(last, show(want), "{}", so_far.escape_ascii());
                unfinished += 1;
            }
        }
        assert!(
            finished > 1000,
            "only {finished} commands had several lines"
        );
        assert!(unfinished > 1000, "only {unfinished} were not finished");
    }
}
