//! The syntax tree. Every node owns its data, so it can outlive the input line.

/// Raw bytes: file names and arguments on Unix are not required to be UTF-8.
pub type Bytes = Vec<u8>;

#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Var(Bytes),
    /// `$0`, `$1`, ...
    Positional(usize),
    /// `$?`
    Status,
    /// `$$`
    Pid,
    /// `$!`
    LastBackground,
    /// `$#`
    Count,
    /// `$@` and `$*`
    All {
        star: bool,
    },
}

/// Quoting is recorded per part because it decides what happens later: only
/// unquoted text is split into fields, matched as a glob or tilde-expanded.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    Lit { text: Bytes, quoted: bool },
    Param { param: Param, quoted: bool },
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Word(pub Vec<Part>);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RedirKind {
    Read,
    Write,
    Append,
    /// `N>&M` or `N<&M`; the target is a descriptor number or `-`.
    Dup,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Redir {
    pub fd: i32,
    pub kind: RedirKind,
    pub target: Word,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Command {
    pub assigns: Vec<(Bytes, Word)>,
    pub words: Vec<Word>,
    pub redirs: Vec<Redir>,
    /// The source text, shown by `jobs` and `flight`.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    pub negated: bool,
    pub commands: Vec<Command>,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Connector {
    And,
    Or,
}

/// Pipelines joined by `&&` and `||`, which have equal precedence and
/// associate to the left.
#[derive(Debug, Clone, PartialEq)]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<(Connector, Pipeline)>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub list: AndOr,
    pub background: bool,
}
