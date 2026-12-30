//! Pathname expansion: `*`, `?` and `[...]`.

use crate::ast::Bytes;
use crate::expand::QByte;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Returns the sorted paths matching the pattern. The result is empty if
/// nothing matches or the field has no unquoted glob character.
pub fn expand(field: &[QByte]) -> Vec<Bytes> {
    if !has_magic(field) {
        return Vec::new();
    }
    let mut paths = vec![Bytes::new()];
    let mut parts = field.split(|&(c, _)| c == b'/').peekable();
    while let Some(part) = parts.next() {
        let mut next = Vec::new();
        for base in &paths {
            if has_magic(part) {
                next.extend(list(base, part));
            } else {
                next.push([base.as_slice(), &strip(part)].concat());
            }
        }
        if parts.peek().is_some() {
            next.iter_mut().for_each(|p| p.push(b'/'));
        }
        paths = next;
    }
    // Literal components after a glob, as in `*/Cargo.toml`, may not exist. What
    // the last component matched does, and asking again would be slow for many
    // files, above all on a network drive or a Windows drive in WSL.
    if !field
        .rsplit(|&(c, _)| c == b'/')
        .next()
        .is_some_and(has_magic)
    {
        paths.retain(|p| fs::symlink_metadata(OsStr::from_bytes(p)).is_ok());
    }
    paths.sort();
    paths
}

fn has_magic(p: &[QByte]) -> bool {
    p.iter().any(|q| matches!(q, (b'*' | b'?' | b'[', false)))
}

fn strip(p: &[QByte]) -> Bytes {
    p.iter().map(|&(c, _)| c).collect()
}

fn list(base: &[u8], pattern: &[QByte]) -> Vec<Bytes> {
    let dir = if base.is_empty() { b"." } else { base };
    let Ok(entries) = fs::read_dir(Path::new(OsStr::from_bytes(dir))) else {
        return Vec::new();
    };
    let want_hidden = pattern[0].0 == b'.';
    let mut names: Vec<Bytes> = entries
        .flatten()
        .map(|e| e.file_name().as_bytes().to_vec())
        .collect();
    if want_hidden {
        names.extend([b".".to_vec(), b"..".to_vec()]); // read_dir omits these
    }
    names.retain(|n| (n[0] != b'.' || want_hidden) && matches(pattern, n));
    names.iter().map(|n| [base, n].concat()).collect()
}

/// Matches with backtracking only to the most recent `*`, which is enough
/// because an earlier `*` can never need to match more. This keeps the worst
/// case at O(pattern * name) instead of exponential.
fn matches(pattern: &[QByte], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let mut retry: Option<(usize, usize)> = None;
    loop {
        let step = match pattern.get(p) {
            None if n == name.len() => return true,
            None => None,
            Some((b'*', false)) => {
                retry = Some((p + 1, n));
                p += 1;
                continue;
            }
            Some(_) if n == name.len() => return false,
            Some(_) => match_one(&pattern[p..], &name[n..]),
        };
        match (step, retry) {
            (Some((dp, dn)), _) => {
                p += dp;
                n += dn;
            }
            (None, Some((after_star, from))) if from < name.len() => {
                retry = Some((after_star, from + 1));
                p = after_star;
                n = from + 1;
            }
            _ => return false,
        }
    }
}

/// Matches one pattern element against the start of `name`, returning how
/// much of each was used.
fn match_one(pattern: &[QByte], name: &[u8]) -> Option<(usize, usize)> {
    match pattern[0] {
        (b'?', false) => {
            // One character, which may be several bytes of UTF-8.
            let tail = name[1..].iter().take_while(|&&c| c & 0xC0 == 0x80);
            let len = if name[0] >= 0xC0 { 1 + tail.count() } else { 1 };
            Some((1, len))
        }
        (b'[', false) => match bracket(pattern, name[0]) {
            Some((len, true)) => Some((len, 1)),
            Some((_, false)) => None,
            None => (name[0] == b'[').then_some((1, 1)), // no closing `]`
        },
        (c, _) => (name[0] == c).then_some((1, 1)),
    }
}

/// Parses `[abc]`, `[a-z]` or `[!abc]`. Returns its length and whether `c` is
/// in the set, or `None` if there is no closing bracket.
fn bracket(pattern: &[QByte], c: u8) -> Option<(usize, bool)> {
    let mut i = 1;
    let negated = matches!(pattern.get(i), Some((b'!' | b'^', false)));
    i += usize::from(negated);
    let first = i;
    let mut hit = false;
    loop {
        let (lo, quoted) = *pattern.get(i)?;
        if lo == b']' && !quoted && i > first {
            return Some((i + 1, hit != negated));
        }
        if let Some((name, len)) = class(&pattern[i..]) {
            hit |= in_class(&name, c);
            i += len;
            continue;
        }
        match (pattern.get(i + 1), pattern.get(i + 2)) {
            (Some((b'-', false)), Some(&(hi, q))) if hi != b']' || q => {
                hit |= (lo..=hi).contains(&c);
                i += 3;
            }
            _ => {
                hit |= lo == c;
                i += 1;
            }
        }
    }
}

/// Recognises `[:name:]` inside a bracket. Returns the name and its length.
fn class(pattern: &[QByte]) -> Option<(Bytes, usize)> {
    let text = strip(pattern);
    let rest = text.strip_prefix(b"[:")?;
    let len = rest.windows(2).position(|w| w == b":]")?;
    Some((rest[..len].to_vec(), len + 4))
}

fn in_class(name: &[u8], c: u8) -> bool {
    match name {
        b"alpha" => c.is_ascii_alphabetic(),
        b"digit" => c.is_ascii_digit(),
        b"alnum" => c.is_ascii_alphanumeric(),
        b"upper" => c.is_ascii_uppercase(),
        b"lower" => c.is_ascii_lowercase(),
        b"space" => c.is_ascii_whitespace() || c == 0x0b,
        b"blank" => c == b' ' || c == b'\t',
        b"punct" => c.is_ascii_punctuation(),
        b"xdigit" => c.is_ascii_hexdigit(),
        b"cntrl" => c.is_ascii_control(),
        b"print" => c == b' ' || c.is_ascii_graphic(),
        b"graph" => c.is_ascii_graphic(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, name: &str) -> bool {
        let p: Vec<QByte> = pattern.bytes().map(|c| (c, false)).collect();
        matches(&p, name.as_bytes())
    }

    #[test]
    fn patterns() {
        assert!(m("*.rs", "main.rs"));
        assert!(!m("*.rs", "main.rc"));
        assert!(m("a*b*c", "aXbYbZc"));
        assert!(!m("a*b*c", "aXbY"));
        assert!(m("*", ""));
        assert!(m("a?c", "abc"));
        assert!(m("?", "é"));
        assert!(m("[a-c]x", "bx"));
        assert!(!m("[!a-c]x", "bx"));
        assert!(m("[]a]", "]"));
        assert!(m("[a", "[a"));
        assert!(m("[a-]", "-"));
        assert!(m("[[:digit:]x]", "7") && m("[[:digit:]x]", "x"));
        assert!(!m("[![:alpha:]]", "q"));
    }

    #[test]
    fn many_stars_do_not_blow_up() {
        assert!(!m(&"a*".repeat(30), &"a".repeat(29)));
        assert!(!m(&("*a".repeat(30) + "b"), &"a".repeat(500)));
    }

    #[test]
    fn walks_directories() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["b.txt", "a.txt", ".hidden", "sub/x.txt"] {
            let p = dir.path().join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "").unwrap();
        }
        let run = |pat: &str| -> Vec<String> {
            let full = format!("{}/{pat}", dir.path().display());
            let field: Vec<QByte> = full.bytes().map(|c| (c, false)).collect();
            let skip = dir.path().as_os_str().len() + 1;
            expand(&field)
                .iter()
                .map(|p| String::from_utf8_lossy(&p[skip..]).into_owned())
                .collect()
        };
        assert_eq!(run("*.txt"), ["a.txt", "b.txt"]);
        assert_eq!(run("*/x.txt"), ["sub/x.txt"]);
        assert_eq!(run("*/"), ["sub/"]);
        assert_eq!(run("*/nope"), [""; 0]);
        assert_eq!(run("su*/*.txt"), ["sub/x.txt"]);
        assert_eq!(run(".h*"), [".hidden"]);
        assert!(run("nope*").is_empty());
    }
}
