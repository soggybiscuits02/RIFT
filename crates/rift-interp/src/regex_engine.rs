//! `std/regex` — Thompson NFA (PikeVM) engine, zero dependencies.
//!
//! Leftmost-first match semantics (Perl-like priority order) in
//! O(n·m) time (n = input chars, m = program size); capture groups
//! are tracked per thread. The C mirror in rift-cgen's v0.5 runtime
//! implements the identical algorithm so interp/native agree.
//!
//! Syntax: literals, `.` (any char except `\n`), `[...]` classes
//! (ranges, negation, `\d\w\s` shorthands), `(...)` capture groups
//! (and `(?:...)`), `|` alternation, `*` `+` `?` greedy quantifiers,
//! `^`/`$` anchors, backslash escapes. `{m,n}` is not supported
//! (`{` is a literal).
//!
//! Bad patterns surface as fallible trap E152 (the codebase idiom
//! for `!Err` builtin failures: `presult` converts them to Err
//! values inside `!Err(T)` functions).

use crate::runtime::Ctx;
use crate::trap::{RiftTrap, TResult};
use crate::val::{py_str, Value};

// ------------------------------------------------------------------ AST
#[derive(Debug, Clone)]
enum Ast {
    Empty,
    Char(char),
    Any,
    Class { neg: bool, ranges: Vec<(char, char)> },
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Star(Box<Ast>),
    Plus(Box<Ast>),
    Opt(Box<Ast>),
    Group(usize, Box<Ast>),
    AssertStart,
    AssertEnd,
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    groups: usize,
}

type PRes<T> = Result<T, String>;

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_alt(&mut self) -> PRes<Ast> {
        let mut branches = vec![self.parse_concat()?];
        while self.eat('|') {
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> PRes<Ast> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            items.push(self.parse_repeat()?);
        }
        if items.is_empty() {
            Ok(Ast::Empty)
        } else if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Ast::Concat(items))
        }
    }

    fn parse_repeat(&mut self) -> PRes<Ast> {
        let atom = self.parse_atom()?;
        let mut node = atom;
        loop {
            match self.peek() {
                Some('*') => {
                    self.next();
                    node = Ast::Star(Box::new(node));
                }
                Some('+') => {
                    self.next();
                    node = Ast::Plus(Box::new(node));
                }
                Some('?') => {
                    self.next();
                    node = Ast::Opt(Box::new(node));
                }
                _ => break,
            }
        }
        Ok(node)
    }

    fn parse_atom(&mut self) -> PRes<Ast> {
        match self.next() {
            None => Err("unexpected end of pattern".to_string()),
            Some('(') => {
                // (?:...) non-capturing
                let noncap = if self.peek() == Some('?') {
                    self.next();
                    if !self.eat(':') {
                        return Err("unsupported group syntax (?(...)".to_string());
                    }
                    true
                } else {
                    false
                };
                let idx = if noncap {
                    0
                } else {
                    self.groups += 1;
                    self.groups
                };
                let inner = self.parse_alt()?;
                if !self.eat(')') {
                    return Err("unclosed group".to_string());
                }
                if noncap {
                    Ok(inner)
                } else {
                    Ok(Ast::Group(idx, Box::new(inner)))
                }
            }
            Some('[') => self.parse_class(),
            Some('.') => Ok(Ast::Any),
            Some('^') => Ok(Ast::AssertStart),
            Some('$') => Ok(Ast::AssertEnd),
            Some('*') | Some('+') | Some('?') => Err("dangling quantifier".to_string()),
            Some('\\') => self.parse_escape(false).map(|e| match e {
                Escaped::Class { neg, ranges } => Ast::Class { neg, ranges },
                Escaped::Ch(c) => Ast::Char(c),
            }),
            Some(c) => Ok(Ast::Char(c)),
        }
    }

    fn parse_escape(&mut self, in_class: bool) -> PRes<Escaped> {
        let c = match self.next() {
            None => return Err("trailing backslash".to_string()),
            Some(c) => c,
        };
        let shorthand = |neg: bool, ranges: Vec<(char, char)>| Escaped::Class { neg, ranges };
        match c {
            'd' => Ok(shorthand(false, vec![('0', '9')])),
            'D' => Ok(shorthand(true, vec![('0', '9')])),
            'w' => Ok(shorthand(false, vec![('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')])),
            'W' => Ok(shorthand(true, vec![('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')])),
            's' => Ok(shorthand(
                false,
                vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r'), ('\x0c', '\x0c'), ('\x0b', '\x0b')],
            )),
            'S' => Ok(shorthand(
                true,
                vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r'), ('\x0c', '\x0c'), ('\x0b', '\x0b')],
            )),
            'n' => Ok(Escaped::Ch('\n')),
            't' => Ok(Escaped::Ch('\t')),
            'r' => Ok(Escaped::Ch('\r')),
            '0' => Ok(Escaped::Ch('\0')),
            other => {
                let _ = in_class;
                Ok(Escaped::Ch(other))
            }
        }
    }

    fn parse_class(&mut self) -> PRes<Ast> {
        let mut neg = false;
        if self.eat('^') {
            neg = true;
        }
        let mut ranges: Vec<(char, char)> = Vec::new();
        let mut first = true;
        loop {
            match self.next() {
                None => return Err("unclosed character class".to_string()),
                Some(']') if !first => break,
                Some('\\') => {
                    first = false;
                    // shorthands inside a class contribute ranges;
                    // negated shorthands are not representable here
                    // and are approximated by their positive ranges
                    // (documented subset).
                    match self.parse_escape(true)? {
                        Escaped::Class { neg: _, ranges: rs } => ranges.extend(rs),
                        Escaped::Ch(c) => {
                            ranges.push((c, c));
                            self.class_range_tail(&mut ranges, c)?;
                        }
                    }
                }
                Some(c) => {
                    first = false;
                    ranges.push((c, c));
                    self.class_range_tail(&mut ranges, c)?;
                }
            }
        }
        Ok(Ast::Class { neg, ranges })
    }

    fn class_range_tail(&mut self, ranges: &mut Vec<(char, char)>, lo: char) -> PRes<()> {
        if self.peek() == Some('-')
            && self.chars.get(self.pos + 1).map(|c| *c != ']').unwrap_or(false)
        {
            self.next(); // '-'
            let hi = match self.next() {
                Some('\\') => match self.parse_escape(true)? {
                    Escaped::Ch(c) => c,
                    Escaped::Class { .. } => return Err("bad character range".to_string()),
                },
                Some(c) => c,
                None => return Err("unclosed character class".to_string()),
            };
            if hi < lo {
                return Err("bad character range (reversed)".to_string());
            }
            let n = ranges.len();
            ranges[n - 1] = (lo, hi);
        }
        Ok(())
    }
}

enum Escaped {
    Class { neg: bool, ranges: Vec<(char, char)> },
    Ch(char),
}

// ------------------------------------------------------------------ program
#[derive(Debug, Clone)]
enum Inst {
    Char(char),
    Any,
    Class { neg: bool, ranges: Vec<(char, char)> },
    Split(usize, usize),
    Jmp(usize),
    Save(usize),
    AssertStart,
    AssertEnd,
    Match,
}

pub struct Regex {
    prog: Vec<Inst>,
    groups: usize,
}

impl Regex {
    pub fn compile(pattern: &str) -> Result<Regex, String> {
        let mut p = Parser {
            chars: pattern.chars().collect(),
            pos: 0,
            groups: 0,
        };
        let ast = p.parse_alt()?;
        if p.pos != p.chars.len() {
            return Err("unmatched ')'".to_string());
        }
        let mut prog: Vec<Inst> = vec![Inst::Save(0)];
        emit(&ast, &mut prog);
        prog.push(Inst::Save(1));
        prog.push(Inst::Match);
        Ok(Regex {
            prog,
            groups: p.groups,
        })
    }

    pub fn group_count(&self) -> usize {
        self.groups
    }
}

fn emit(ast: &Ast, prog: &mut Vec<Inst>) {
    match ast {
        Ast::Empty => {}
        Ast::Char(c) => prog.push(Inst::Char(*c)),
        Ast::Any => prog.push(Inst::Any),
        Ast::Class { neg, ranges } => prog.push(Inst::Class {
            neg: *neg,
            ranges: ranges.clone(),
        }),
        Ast::AssertStart => prog.push(Inst::AssertStart),
        Ast::AssertEnd => prog.push(Inst::AssertEnd),
        Ast::Concat(items) => {
            for it in items {
                emit(it, prog);
            }
        }
        Ast::Group(idx, inner) => {
            prog.push(Inst::Save(2 * idx));
            emit(inner, prog);
            prog.push(Inst::Save(2 * idx + 1));
        }
        Ast::Alt(branches) => {
            // chain of splits; each branch except the last is
            // followed by a jump to the end.
            let mut jmps = Vec::new();
            for (i, br) in branches.iter().enumerate() {
                if i + 1 < branches.len() {
                    let split_at = prog.len();
                    prog.push(Inst::Split(0, 0));
                    let body_at = prog.len();
                    emit(br, prog);
                    let jmp_at = prog.len();
                    prog.push(Inst::Jmp(0));
                    jmps.push(jmp_at);
                    let next_at = prog.len();
                    prog[split_at] = Inst::Split(body_at, next_at);
                } else {
                    emit(br, prog);
                }
            }
            let end = prog.len();
            for j in jmps {
                prog[j] = Inst::Jmp(end);
            }
        }
        Ast::Star(inner) => {
            let split_at = prog.len();
            prog.push(Inst::Split(0, 0)); // prefer body (greedy)
            let body_at = prog.len();
            emit(inner, prog);
            prog.push(Inst::Jmp(split_at));
            let end = prog.len();
            prog[split_at] = Inst::Split(body_at, end);
        }
        Ast::Plus(inner) => {
            let body_at = prog.len();
            emit(inner, prog);
            let split_at = prog.len();
            prog.push(Inst::Split(body_at, split_at + 1)); // prefer loop
        }
        Ast::Opt(inner) => {
            let split_at = prog.len();
            prog.push(Inst::Split(0, 0)); // prefer body (greedy)
            let body_at = prog.len();
            emit(inner, prog);
            let end = prog.len();
            prog[split_at] = Inst::Split(body_at, end);
        }
    }
}

// ------------------------------------------------------------------ PikeVM
type Caps = Vec<Option<usize>>; // char-index positions, 2*(groups+1)

struct Thread {
    pc: usize,
    caps: Caps,
}

fn class_matches(neg: bool, ranges: &[(char, char)], c: char) -> bool {
    let inside = ranges.iter().any(|(lo, hi)| c >= *lo && c <= *hi);
    inside != neg
}

impl Regex {
    fn add_thread(
        &self,
        list: &mut Vec<Thread>,
        visited: &mut Vec<bool>,
        pc: usize,
        pos: usize,
        caps: Caps,
        text_len: usize,
    ) {
        if pc >= self.prog.len() || visited[pc] {
            return;
        }
        visited[pc] = true;
        match &self.prog[pc] {
            Inst::Jmp(to) => {
                let to = *to;
                self.add_thread(list, visited, to, pos, caps, text_len);
            }
            Inst::Split(a, b) => {
                let (a, b) = (*a, *b);
                self.add_thread(list, visited, a, pos, caps.clone(), text_len);
                self.add_thread(list, visited, b, pos, caps, text_len);
            }
            Inst::Save(slot) => {
                let slot = *slot;
                let mut caps = caps;
                if slot < caps.len() {
                    caps[slot] = Some(pos);
                }
                self.add_thread(list, visited, pc + 1, pos, caps, text_len);
            }
            Inst::AssertStart => {
                if pos == 0 {
                    self.add_thread(list, visited, pc + 1, pos, caps, text_len);
                }
            }
            Inst::AssertEnd => {
                if pos == text_len {
                    self.add_thread(list, visited, pc + 1, pos, caps, text_len);
                }
            }
            _ => {
                list.push(Thread { pc, caps });
            }
        }
    }

    /// Leftmost-first search starting at char index `from`.
    /// Returns capture slots (char indices) on match.
    fn search(&self, text: &[char], from: usize) -> Option<Caps> {
        let nslots = 2 * (self.groups + 1);
        let mut clist: Vec<Thread> = Vec::new();
        let mut nlist: Vec<Thread> = Vec::new();
        let mut cvis = vec![false; self.prog.len()];
        let mut matched: Option<Caps> = None;
        let mut sp = from;
        loop {
            if matched.is_none() {
                let mut caps = vec![None; nslots];
                caps[0] = Some(sp);
                self.add_thread(&mut clist, &mut cvis, 0, sp, caps, text.len());
            }
            if clist.is_empty() {
                if matched.is_some() || sp >= text.len() {
                    break;
                }
                // no threads and no match yet: move start forward
                sp += 1;
                cvis.iter_mut().for_each(|v| *v = false);
                continue;
            }
            let mut nvis = vec![false; self.prog.len()];
            let mut i = 0;
            while i < clist.len() {
                let pc = clist[i].pc;
                let caps = clist[i].caps.clone();
                match &self.prog[pc] {
                    Inst::Char(c) => {
                        if sp < text.len() && text[sp] == *c {
                            self.add_thread(&mut nlist, &mut nvis, pc + 1, sp + 1, caps, text.len());
                        }
                    }
                    Inst::Any => {
                        if sp < text.len() && text[sp] != '\n' {
                            self.add_thread(&mut nlist, &mut nvis, pc + 1, sp + 1, caps, text.len());
                        }
                    }
                    Inst::Class { neg, ranges } => {
                        if sp < text.len() && class_matches(*neg, ranges, text[sp]) {
                            self.add_thread(&mut nlist, &mut nvis, pc + 1, sp + 1, caps, text.len());
                        }
                    }
                    Inst::Match => {
                        matched = Some(caps);
                        break; // cut lower-priority threads
                    }
                    _ => {}
                }
                i += 1;
            }
            std::mem::swap(&mut clist, &mut nlist);
            nlist.clear();
            cvis = nvis;
            sp += 1;
            if sp > text.len() {
                break;
            }
            if clist.is_empty() && matched.is_some() {
                break;
            }
        }
        matched
    }
}

// ------------------------------------------------------------------ results
pub struct MatchInfo {
    pub start_b: usize, // byte offsets
    pub end_b: usize,
    pub groups: Vec<String>, // [whole, g1, g2, ...]; "" when unset
}

fn byte_offsets(text: &str) -> Vec<usize> {
    // map char index -> byte index (len = char_count + 1)
    let mut offs: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    offs.push(text.len());
    offs
}

impl Regex {
    fn to_match(&self, text: &str, chars: &[char], caps: &Caps) -> MatchInfo {
        let offs = byte_offsets(text);
        let grp = |a: Option<usize>, b: Option<usize>| -> String {
            match (a, b) {
                (Some(s), Some(e)) => chars[s.min(chars.len())..e.min(chars.len())]
                    .iter()
                    .collect(),
                _ => String::new(),
            }
        };
        let mut groups = Vec::with_capacity(self.groups + 1);
        for g in 0..=self.groups {
            groups.push(grp(caps[2 * g], caps[2 * g + 1]));
        }
        MatchInfo {
            start_b: caps[0].map(|i| offs[i.min(offs.len() - 1)]).unwrap_or(0),
            end_b: caps[1].map(|i| offs[i.min(offs.len() - 1)]).unwrap_or(0),
            groups,
        }
    }

    pub fn find(&self, text: &str) -> Option<MatchInfo> {
        let chars: Vec<char> = text.chars().collect();
        self.caps_to_match(text, &chars, self.search(&chars, 0)?)
    }

    fn caps_to_match(&self, text: &str, chars: &[char], caps: Caps) -> Option<MatchInfo> {
        if caps[0].is_none() || caps[1].is_none() {
            return None;
        }
        Some(self.to_match(text, chars, &caps))
    }

    pub fn find_all(&self, text: &str) -> Vec<MatchInfo> {
        let chars: Vec<char> = text.chars().collect();
        let offs = byte_offsets(text);
        let mut out = Vec::new();
        let mut from = 0usize;
        while from <= chars.len() {
            let caps = match self.search(&chars, from) {
                Some(c) => c,
                None => break,
            };
            let m = match self.caps_to_match(text, &chars, caps) {
                Some(m) => m,
                None => break,
            };
            let (s_c, e_c) = (
                char_index_of(&offs, m.start_b),
                char_index_of(&offs, m.end_b),
            );
            out.push(m);
            from = if e_c > s_c { e_c } else { e_c + 1 };
        }
        out
    }

    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        self.search(&chars, 0).is_some()
    }

    /// `$0`..`$9` whole/group refs, `$$` literal dollar.
    pub fn replace(&self, text: &str, rep: &str) -> String {
        let matches = self.find_all(text);
        if matches.is_empty() {
            return text.to_string();
        }
        let mut out = String::new();
        let mut last = 0usize;
        for m in &matches {
            out.push_str(&text[last..m.start_b]);
            let mut cs = rep.chars().peekable();
            while let Some(c) = cs.next() {
                if c == '$' {
                    let nxt = cs.peek().copied();
                    match nxt {
                        Some('$') => {
                            cs.next();
                            out.push('$');
                        }
                        Some(d) if d.is_ascii_digit() => {
                            cs.next();
                            let gi = d.to_digit(10).unwrap() as usize;
                            if gi < m.groups.len() {
                                out.push_str(&m.groups[gi]);
                            }
                        }
                        _ => out.push('$'),
                    }
                } else {
                    out.push(c);
                }
            }
            last = m.end_b;
        }
        out.push_str(&text[last..]);
        out
    }
}

fn char_index_of(offs: &[usize], byte: usize) -> usize {
    offs.iter().position(|o| *o == byte).unwrap_or(offs.len() - 1)
}

// ------------------------------------------------------------------ builtin API
fn match_value(m: &MatchInfo) -> Value {
    Value::dict_from_strs(vec![
        ("__type__".to_string(), Value::Str("Match".to_string())),
        ("text".to_string(), Value::Str(m.groups[0].clone())),
        ("start".to_string(), Value::Int(m.start_b as i128)),
        ("end".to_string(), Value::Int(m.end_b as i128)),
        (
            "groups".to_string(),
            Value::list_new(
                m.groups
                    .iter()
                    .map(|g| Value::Str(g.clone()))
                    .collect(),
            ),
        ),
    ])
}

pub fn builtin(ctx: &mut Ctx, name: &str, args: &[Value], sym: &str) -> TResult<Value> {
    let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::None);
    let pat = py_str(&arg(0));
    let subject = py_str(&arg(1));
    // Fuel: input length ticks (spec), charged before matching.
    ctx.charge_fuel(subject.len() as i128, sym)?;
    let re = Regex::compile(&pat).map_err(|e| {
        RiftTrap::fallible(
            "E152",
            format!("bad regex pattern '{}': {}", pat, e),
            sym,
        )
    })?;
    match name {
        "regex.is_match" => Ok(Value::Bool(re.is_match(&subject))),
        "regex.find" => Ok(match re.find(&subject) {
            Some(m) => match_value(&m),
            None => Value::None,
        }),
        "regex.find_all" => Ok(Value::list_new(
            re.find_all(&subject).iter().map(match_value).collect(),
        )),
        "regex.replace" => {
            let rep = py_str(&arg(2));
            Ok(Value::Str(re.replace(&subject, &rep)))
        }
        _ => Err(RiftTrap::new(
            "E162",
            format!("unknown builtin '{}'", name),
            sym,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(pat: &str, text: &str) -> Option<MatchInfo> {
        Regex::compile(pat).unwrap().find(text)
    }

    #[test]
    fn literal_and_dot() {
        let m = find("a.c", "xxabcyy").unwrap();
        assert_eq!(m.groups[0], "abc");
        assert_eq!(m.start_b, 2);
        assert!(find("a.c", "a\nc").is_none());
    }

    #[test]
    fn classes_and_ranges() {
        let m = find("[0-9]+", "ab123cd").unwrap();
        assert_eq!(m.groups[0], "123");
        let m = find("[^0-9]+", "123abc").unwrap();
        assert_eq!(m.groups[0], "abc");
        let m = find("\\d\\w\\s", "1a ").unwrap();
        assert_eq!(m.groups[0], "1a ");
    }

    #[test]
    fn groups_alt_star() {
        let m = find("(ab|cd)+e", "xcdabey").unwrap();
        assert_eq!(m.groups[0], "cdabe");
        assert_eq!(m.groups[1], "ab");
        let m = find("a(b)?c", "ac").unwrap();
        assert_eq!(m.groups[1], "");
        let m = find("a(b)?c", "abc").unwrap();
        assert_eq!(m.groups[1], "b");
    }

    #[test]
    fn anchors() {
        assert!(find("^abc$", "abc").is_some());
        assert!(find("^abc$", "xabc").is_none());
        assert!(find("^abc$", "abcx").is_none());
        assert!(find("a$", "ba").is_some());
    }

    #[test]
    fn leftmost_first() {
        // alternation priority: first branch wins (Perl-like)
        let m = find("a|ab", "ab").unwrap();
        assert_eq!(m.groups[0], "a");
        let m = find("ab|a", "ab").unwrap();
        assert_eq!(m.groups[0], "ab");
    }

    #[test]
    fn find_all_and_replace() {
        let re = Regex::compile("(\\w+)@(\\w+)").unwrap();
        let all = re.find_all("a@b c@d");
        assert_eq!(all.len(), 2);
        assert_eq!(all[1].groups[2], "d");
        assert_eq!(re.replace("a@b", "$2.$1 ($0)"), "b.a (a@b)");
        assert_eq!(re.replace("a@b", "$$x"), "$x");
        let re2 = Regex::compile(" +").unwrap();
        assert_eq!(re2.replace("a  b   c", " "), "a b c");
    }

    #[test]
    fn bad_patterns() {
        assert!(Regex::compile("(").is_err());
        assert!(Regex::compile("[a").is_err());
        assert!(Regex::compile("*a").is_err());
        assert!(Regex::compile("a\\").is_err());
        assert!(Regex::compile("[z-a]").is_err());
    }

    #[test]
    fn empty_matches() {
        let re = Regex::compile("x*").unwrap();
        let all = re.find_all("ab");
        assert_eq!(all.len(), 3); // "", "", "" at 0,1,2
        assert!(re.is_match(""));
    }

    #[test]
    fn noncap_group() {
        let m = find("(?:ab)+", "zabab").unwrap();
        assert_eq!(m.groups[0], "abab");
        assert_eq!(m.groups.len(), 1);
    }
}
