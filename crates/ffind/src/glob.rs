//! Name and path patterns.
//!
//! * `word`          substring of the name (Everything-style). With `-x`, the whole name.
//! * `*.rs`, `a?c`, `[a-z]*`   glob over the whole name.
//! * `src/*.rs`      contains `/`: glob over the path, matched against any suffix that
//!                   starts at a component boundary. `*` and `?` don't cross `/`.
//! * `/usr/**/*.h`   leading `/`: anchored to the absolute path. `**/` = zero or more dirs.

use memchr::memmem;

#[derive(Debug, Clone)]
enum Tok {
    Lit(u32),
    Any,
    Star,
    /// `**` not followed by `/`: anything, including `/`.
    DStar,
    /// `**/`: zero or more whole directories.
    DStarDir,
    Class(Vec<(u32, u32)>, bool),
}

#[derive(Debug)]
enum Kind {
    All,
    /// Prebuilt searcher (case-sensitive), or the lowered needle (case-insensitive).
    Substr(Vec<u8>, memmem::Finder<'static>),
    Exact(Vec<u8>),
    /// Fast paths for the most common globs: `*.ext`, `prefix*`.
    EndsWith(Vec<u8>),
    StartsWith(Vec<u8>),
    NameGlob(Vec<Tok>),
    Path { toks: Vec<Tok>, last: Option<Vec<Tok>> },
}

#[derive(Debug)]
pub struct Pattern {
    kind: Kind,
    icase: bool,
}

/// Decodes one UTF-8 char at `i`; invalid bytes map to U+DC80..U+DCFF, one byte each.
#[inline]
fn char_at(s: &[u8], i: usize) -> (u32, usize) {
    let b = s[i];
    if b < 0x80 {
        return (b as u32, i + 1);
    }
    let (len, init) = if b & 0xE0 == 0xC0 {
        (2, (b & 0x1F) as u32)
    } else if b & 0xF0 == 0xE0 {
        (3, (b & 0x0F) as u32)
    } else if b & 0xF8 == 0xF0 {
        (4, (b & 0x07) as u32)
    } else {
        return (0xDC00 + b as u32, i + 1);
    };
    if i + len > s.len() {
        return (0xDC00 + b as u32, i + 1);
    }
    let mut c = init;
    for k in 1..len {
        let cb = s[i + k];
        if cb & 0xC0 != 0x80 {
            return (0xDC00 + b as u32, i + 1);
        }
        c = (c << 6) | (cb & 0x3F) as u32;
    }
    (c, i + len)
}

#[inline]
fn fold(c: u32, icase: bool) -> u32 {
    if icase && (b'A' as u32..=b'Z' as u32).contains(&c) {
        c + 32
    } else {
        c
    }
}

#[inline]
fn tok_match(t: &Tok, c: u32, icase: bool) -> bool {
    let c = fold(c, icase);
    match t {
        Tok::Lit(l) => *l == c,
        Tok::Any => c != '/' as u32,
        Tok::Class(ranges, neg) => {
            c != '/' as u32 && (ranges.iter().any(|&(a, b)| a <= c && c <= b) != *neg)
        }
        _ => false,
    }
}

fn has_meta(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, b'*' | b'?' | b'['))
}

fn tokenize(s: &str, icase: bool) -> Vec<Tok> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let lc = |c: char| fold(c as u32, icase);
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' if i + 1 < chars.len() => {
                out.push(Tok::Lit(lc(chars[i + 1])));
                i += 2;
                continue;
            }
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        out.push(Tok::DStarDir);
                        i += 3;
                    } else {
                        out.push(Tok::DStar);
                        i += 2;
                    }
                    continue;
                }
                out.push(Tok::Star);
            }
            '?' => out.push(Tok::Any),
            '[' => {
                // Find the closing bracket; a leading ']' is literal.
                let mut j = i + 1;
                let neg = j < chars.len() && (chars[j] == '!' || chars[j] == '^');
                if neg {
                    j += 1;
                }
                let body_start = j;
                if j < chars.len() && chars[j] == ']' {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j >= chars.len() {
                    out.push(Tok::Lit('[' as u32)); // unterminated: literal
                } else {
                    let body = &chars[body_start..j];
                    let mut ranges = Vec::new();
                    let mut k = 0;
                    while k < body.len() {
                        let a = lc(body[k]);
                        if k + 2 < body.len() && body[k + 1] == '-' {
                            let b = lc(body[k + 2]);
                            ranges.push((a.min(b), a.max(b)));
                            k += 3;
                        } else {
                            ranges.push((a, a));
                            k += 1;
                        }
                    }
                    out.push(Tok::Class(ranges, neg));
                    i = j + 1;
                    continue;
                }
            }
            _ => out.push(Tok::Lit(lc(c))),
        }
        i += 1;
    }
    out
}

/// Greedy wildcard match with one backtrack point. Correct when `*` may match anything,
/// which holds for single names (they never contain `/`).
fn glob_name(p: &[Tok], s: &[u8], icase: bool) -> bool {
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi < p.len() && matches!(p[pi], Tok::Star | Tok::DStar | Tok::DStarDir) {
            star = Some((pi, si));
            pi += 1;
            continue;
        }
        if si < s.len() {
            let (c, nsi) = char_at(s, si);
            if pi < p.len() && tok_match(&p[pi], c, icase) {
                pi += 1;
                si = nsi;
                continue;
            }
        } else if pi == p.len() {
            return true;
        }
        match star {
            Some((sp, ss)) if ss < s.len() => {
                let (_, n) = char_at(s, ss);
                star = Some((sp, n));
                pi = sp + 1;
                si = n;
            }
            _ => return false,
        }
    }
}

/// NFA simulation for path globs (`*` stops at `/`, `**` and `**/` cross it).
fn glob_path(p: &[Tok], s: &[u8], icase: bool) -> bool {
    // State flags: ACTIVE, plus FRESH when the state was just entered (not by staying in
    // a `**/` loop). `**/` may be skipped (zero dirs) only when fresh, and otherwise
    // exits only by consuming a '/', so it always ends on a component boundary.
    const ACTIVE: u8 = 1;
    const FRESH: u8 = 2;
    let n = p.len();
    let closure = |v: &mut Vec<u8>| {
        for k in 0..n {
            let skip = match p[k] {
                Tok::Star | Tok::DStar => v[k] & ACTIVE != 0,
                Tok::DStarDir => v[k] & FRESH != 0,
                _ => false,
            };
            if skip {
                v[k + 1] |= ACTIVE | FRESH;
            }
        }
    };
    let mut cur = vec![0u8; n + 1];
    cur[0] = ACTIVE | FRESH;
    closure(&mut cur);
    let mut nxt = vec![0u8; n + 1];
    let mut i = 0;
    while i < s.len() {
        let (c, ni) = char_at(s, i);
        nxt.iter_mut().for_each(|x| *x = 0);
        let mut any = false;
        for k in 0..n {
            if cur[k] & ACTIVE == 0 {
                continue;
            }
            match &p[k] {
                Tok::Star => {
                    if c != '/' as u32 {
                        nxt[k] |= ACTIVE;
                        any = true;
                    }
                }
                Tok::DStar => {
                    nxt[k] |= ACTIVE;
                    any = true;
                }
                Tok::DStarDir => {
                    nxt[k] |= ACTIVE;
                    if c == '/' as u32 {
                        nxt[k + 1] |= ACTIVE | FRESH;
                    }
                    any = true;
                }
                t => {
                    if tok_match(t, c, icase) {
                        nxt[k + 1] |= ACTIVE | FRESH;
                        any = true;
                    }
                }
            }
        }
        if !any {
            return false;
        }
        closure(&mut nxt);
        std::mem::swap(&mut cur, &mut nxt);
        i = ni;
    }
    cur[n] & ACTIVE != 0
}

fn find_icase_ascii(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if hay.len() < needle.len() {
        return false;
    }
    let f = needle[0];
    let fu = f.to_ascii_uppercase();
    let mut start = 0;
    while let Some(p) = memchr::memchr2(f, fu, &hay[start..]) {
        let at = start + p;
        if at + needle.len() > hay.len() {
            return false;
        }
        if hay[at..at + needle.len()].eq_ignore_ascii_case(needle) {
            return true;
        }
        start = at + 1;
    }
    false
}

impl Pattern {
    pub fn new(src: Option<&str>, icase: bool, exact: bool) -> Pattern {
        let Some(s) = src.filter(|s| !s.is_empty()) else {
            return Pattern { kind: Kind::All, icase };
        };
        let s = if icase { s.to_lowercase() } else { s.to_string() };
        let kind = if s.contains('/') {
            let anchored = s.starts_with('/');
            let body = if anchored { s.clone() } else { format!("**/{s}") };
            let mut toks = tokenize(&body, icase);
            if anchored {
                // Paths are absolute; anchored patterns match from the leading '/'.
            } else {
                // Unanchored: match against the path with its leading '/' included.
                toks.insert(0, Tok::Lit('/' as u32));
            }
            let last_seg = s.rsplit('/').next().unwrap_or("");
            let last = (!last_seg.is_empty() && !last_seg.contains("**")).then(|| tokenize(last_seg, icase));
            Kind::Path { toks, last }
        } else if has_meta(&s) {
            // `*lit`, `lit*`, `*lit*` with a plain literal: no wildcard engine needed.
            let plain = |x: &str| !x.is_empty() && !has_meta(x) && !x.contains('\\');
            let b = s.as_bytes();
            let n = b.len();
            if n >= 2 && b[0] == b'*' && b[n - 1] == b'*' && plain(&s[1..n - 1]) {
                let lit = s[1..n - 1].as_bytes().to_vec();
                Kind::Substr(lit.clone(), memmem::Finder::new(&lit).into_owned())
            } else if n >= 2 && b[0] == b'*' && plain(&s[1..]) {
                Kind::EndsWith(s[1..].as_bytes().to_vec())
            } else if n >= 2 && b[n - 1] == b'*' && plain(&s[..n - 1]) {
                Kind::StartsWith(s[..n - 1].as_bytes().to_vec())
            } else {
                Kind::NameGlob(tokenize(&s, icase))
            }
        } else if exact {
            Kind::Exact(s.into_bytes())
        } else {
            let b = s.into_bytes();
            let f = memmem::Finder::new(&b).into_owned();
            Kind::Substr(b, f)
        };
        Pattern { kind, icase }
    }

    pub fn needs_path(&self) -> bool {
        matches!(self.kind, Kind::Path { .. })
    }

    fn name_inner(&self, name: &[u8]) -> bool {
        let ic = self.icase;
        match &self.kind {
            Kind::All => true,
            Kind::Substr(n, f) => {
                if ic {
                    find_icase_ascii(name, n)
                } else {
                    name.len() >= n.len() && f.find(name).is_some()
                }
            }
            Kind::EndsWith(x) => {
                name.len() >= x.len() && {
                    let t = &name[name.len() - x.len()..];
                    if ic { t.eq_ignore_ascii_case(x) } else { t == x.as_slice() }
                }
            }
            Kind::StartsWith(x) => {
                name.len() >= x.len() && {
                    let t = &name[..x.len()];
                    if ic { t.eq_ignore_ascii_case(x) } else { t == x.as_slice() }
                }
            }
            Kind::Exact(n) => {
                if ic {
                    name.eq_ignore_ascii_case(n)
                } else {
                    name == n.as_slice()
                }
            }
            Kind::NameGlob(t) => glob_name(t, name, ic),
            Kind::Path { last, .. } => last.as_ref().is_none_or(|t| glob_name(t, name, ic)),
        }
    }

    /// Matches a single name (for path patterns: a prefilter on the last component).
    pub fn match_name(&self, name: &[u8]) -> bool {
        if self.icase && !name.is_ascii() {
            if let Ok(s) = std::str::from_utf8(name) {
                return self.name_inner(s.to_lowercase().as_bytes());
            }
        }
        self.name_inner(name)
    }

    /// Full-path check for path patterns (always true for name patterns).
    pub fn match_path(&self, path: &[u8]) -> bool {
        let Kind::Path { toks, .. } = &self.kind else { return true };
        if self.icase && !path.is_ascii() {
            if let Ok(s) = std::str::from_utf8(path) {
                return glob_path(toks, s.to_lowercase().as_bytes(), true);
            }
        }
        glob_path(toks, path, self.icase)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn n(p: &str, ic: bool, s: &str) -> bool {
        Pattern::new(Some(p), ic, false).match_name(s.as_bytes())
    }
    fn p(p: &str, s: &str) -> bool {
        let pat = Pattern::new(Some(p), false, false);
        pat.match_name(s.rsplit('/').next().unwrap().as_bytes()) && pat.match_path(s.as_bytes())
    }
    #[test]
    fn names() {
        assert!(n("std", false, "cstdio"));
        assert!(!n("STD", false, "cstdio"));
        assert!(n("STD", true, "cstdio"));
        assert!(n("*.rs", false, "main.rs"));
        assert!(!n("*.rs", false, "main.rsx"));
        assert!(n("m?in.*", false, "main.rs"));
        assert!(n("[a-c]*", false, "beta"));
        assert!(!n("[!a-c]*", false, "beta"));
        assert!(n("*.JPG", true, "photo.jpg"));
        assert!(n("ÜBER*", true, "über-alles"));
        assert!(n("日本*", false, "日本語.txt"));
        assert!(n("?本語.txt", false, "日本語.txt"));
        assert!(n("*a*b*c*", false, "xxaxxbxxcxx"));
        assert!(!n("*a*b*c*", false, "xxaxxcxxbxx"));
    }
    #[test]
    fn paths() {
        assert!(p("include/*.h", "/usr/include/stdio.h"));
        assert!(!p("include/*.h", "/usr/include/sys/types.h"));
        assert!(p("include/**/*.h", "/usr/include/sys/types.h"));
        assert!(p("include/**/*.h", "/usr/include/stdio.h"));
        assert!(p("/usr/**/types.h", "/usr/include/sys/types.h"));
        assert!(!p("/include/**/types.h", "/usr/include/sys/types.h"));
        assert!(p("sys/types.h", "/usr/include/sys/types.h"));
        assert!(!p("ys/types.h", "/usr/include/sys/types.h"));
        assert!(p("src/**", "/home/x/src/a/b.rs"));
    }
}
