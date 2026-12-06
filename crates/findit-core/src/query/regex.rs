//! Step-capped regular-expression engine for `re:` / `pathre:` filters (`engine/src/regex.zig`).

pub const MAX_INSTS: usize = 384;
pub const MAX_CLASSES: usize = 16;
pub const MAX_BACKTRACK: usize = 256;
pub const STEP_CAP: usize = 40_000;
pub const SEARCH_STEP_CAP: usize = 4_000_000;
pub const MAX_REPEAT: usize = 64;
pub const MAX_UNIT: usize = 64;
pub const MAX_PATTERN: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    BadPattern,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Op {
    #[default]
    Char,
    Any,
    Class,
    Split,
    Jmp,
    Bol,
    Eol,
    WordBoundary,
    NotWordBoundary,
    Match,
}

#[derive(Debug, Clone, Copy, Default)]
struct Inst {
    op: Op,
    arg: u32,
    alt: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct ClassSet {
    bits: [u8; 32],
}

impl ClassSet {
    #[inline]
    fn add(&mut self, b: u8) {
        self.bits[(b >> 3) as usize] |= 1u8 << (b & 7);
    }

    #[inline]
    fn add_range(&mut self, lo: u8, hi: u8) {
        for b in lo..=hi {
            self.add(b);
        }
    }

    #[inline]
    fn has(&self, b: u8) -> bool {
        (self.bits[(b >> 3) as usize] & (1u8 << (b & 7))) != 0
    }

    #[inline]
    fn negate(&mut self) {
        for x in &mut self.bits {
            *x = !*x;
        }
    }

    fn add_digit(&mut self) {
        self.add_range(b'0', b'9');
    }

    fn add_word(&mut self) {
        self.add_range(b'a', b'z');
        self.add_range(b'A', b'Z');
        self.add_range(b'0', b'9');
        self.add(b'_');
    }

    fn add_space(&mut self) {
        self.add(b' ');
        self.add(b'\t');
        self.add(b'\n');
        self.add(b'\r');
        self.add(0x0b);
        self.add(0x0c);
    }
}

#[inline]
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn fold_byte(b: u8, icase: bool) -> u8 {
    if !icase { b } else { b.to_ascii_lowercase() }
}

#[derive(Clone, Copy)]
pub struct Program {
    insts: [Inst; MAX_INSTS],
    n: usize,
    classes: [ClassSet; MAX_CLASSES],
    n_classes: usize,
    pub icase: bool,
    pub budget_exhausted: bool,
}

impl Default for Program {
    fn default() -> Self {
        Self {
            insts: [Inst::default(); MAX_INSTS],
            n: 0,
            classes: [ClassSet::default(); MAX_CLASSES],
            n_classes: 0,
            icase: false,
            budget_exhausted: false,
        }
    }
}

struct Parser<'a> {
    pat: &'a [u8],
    i: usize,
    prog: &'a mut Program,
}

impl<'a> Parser<'a> {
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.pat.get(self.i).copied()
    }

    #[inline]
    fn eat(&mut self, b: u8) -> bool {
        if self.i < self.pat.len() && self.pat[self.i] == b {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn emit(&mut self, inst: Inst) -> Result<usize, Error> {
        if self.prog.n >= MAX_INSTS {
            return Err(Error::BadPattern);
        }
        let at = self.prog.n;
        self.prog.insts[at] = inst;
        self.prog.n += 1;
        Ok(at)
    }

    fn add_class(&mut self, set: ClassSet) -> Result<usize, Error> {
        if self.prog.n_classes >= MAX_CLASSES {
            return Err(Error::BadPattern);
        }
        let at = self.prog.n_classes;
        self.prog.classes[at] = set;
        self.prog.n_classes += 1;
        Ok(at)
    }

    fn parse_alt(&mut self) -> Result<(), Error> {
        let start = self.prog.n;
        self.parse_concat()?;
        while self.peek() == Some(b'|') {
            self.i += 1;
            if self.prog.n >= MAX_INSTS {
                return Err(Error::BadPattern);
            }
            let mut k = self.prog.n;
            while k > start {
                let mut inst = self.prog.insts[k - 1];
                match inst.op {
                    Op::Split => {
                        if (inst.arg as usize) >= start {
                            inst.arg += 1;
                        }
                        if (inst.alt as usize) >= start {
                            inst.alt += 1;
                        }
                    }
                    Op::Jmp if (inst.arg as usize) >= start => {
                        inst.arg += 1;
                    }
                    _ => {}
                }
                self.prog.insts[k] = inst;
                k -= 1;
            }
            self.prog.n += 1;
            let jmp_at = self.emit(Inst {
                op: Op::Jmp,
                arg: 0,
                alt: 0,
            })?;
            let right = self.prog.n;
            self.prog.insts[start] = Inst {
                op: Op::Split,
                arg: (start + 1) as u32,
                alt: right as u32,
            };
            self.parse_concat()?;
            self.prog.insts[jmp_at].arg = self.prog.n as u32;
        }
        Ok(())
    }

    fn at_concat_end(&self) -> bool {
        let Some(c) = self.peek() else {
            return true;
        };
        c == b'|' || c == b')'
    }

    fn parse_concat(&mut self) -> Result<(), Error> {
        while !self.at_concat_end() {
            self.parse_repeat()?;
        }
        Ok(())
    }

    fn parse_repeat(&mut self) -> Result<(), Error> {
        let atom_start = self.prog.n;
        self.parse_atom()?;
        let atom_end = self.prog.n;
        if atom_end == atom_start {
            return Ok(());
        }

        let Some(q) = self.peek() else {
            return Ok(());
        };
        match q {
            b'*' => {
                self.i += 1;
                let lazy = self.eat(b'?');
                self.shift_for_split(atom_start, atom_end)?;
                let _ = self.emit(Inst {
                    op: Op::Jmp,
                    arg: atom_start as u32,
                    alt: 0,
                })?;
                let after = self.prog.n;
                self.set_split(atom_start, atom_start + 1, after, lazy);
            }
            b'+' => {
                self.i += 1;
                let lazy = self.eat(b'?');
                let split_at = self.emit(Inst {
                    op: Op::Split,
                    arg: 0,
                    alt: 0,
                })?;
                self.set_split(split_at, atom_start, split_at + 1, lazy);
            }
            b'?' => {
                self.i += 1;
                let lazy = self.eat(b'?');
                self.shift_for_split(atom_start, atom_end)?;
                let after = self.prog.n;
                self.set_split(atom_start, atom_start + 1, after, lazy);
            }
            b'{' => self.parse_counted(atom_start, atom_end)?,
            _ => {}
        }
        Ok(())
    }

    fn shift_for_split(&mut self, at: usize, _end: usize) -> Result<(), Error> {
        if self.prog.n >= MAX_INSTS {
            return Err(Error::BadPattern);
        }
        let mut k = self.prog.n;
        while k > at {
            let mut inst = self.prog.insts[k - 1];
            match inst.op {
                Op::Split => {
                    if (inst.arg as usize) >= at {
                        inst.arg += 1;
                    }
                    if (inst.alt as usize) >= at {
                        inst.alt += 1;
                    }
                }
                Op::Jmp if (inst.arg as usize) >= at => {
                    inst.arg += 1;
                }
                _ => {}
            }
            self.prog.insts[k] = inst;
            k -= 1;
        }
        self.prog.n += 1;
        self.prog.insts[at] = Inst {
            op: Op::Split,
            arg: 0,
            alt: 0,
        };
        Ok(())
    }

    fn set_split(&mut self, at: usize, body: usize, skip: usize, lazy: bool) {
        self.prog.insts[at] = if lazy {
            Inst {
                op: Op::Split,
                arg: skip as u32,
                alt: body as u32,
            }
        } else {
            Inst {
                op: Op::Split,
                arg: body as u32,
                alt: skip as u32,
            }
        };
    }

    fn parse_counted(&mut self, atom_start: usize, atom_end: usize) -> Result<(), Error> {
        let save_i = self.i;
        self.i += 1; // '{'
        let mut lo: usize = 0;
        let mut have_lo = false;
        while let Some(c) = self.peek() {
            if !c.is_ascii_digit() {
                break;
            }
            lo = lo * 10 + usize::from(c - b'0');
            have_lo = true;
            self.i += 1;
            if lo > MAX_REPEAT {
                return Err(Error::BadPattern);
            }
        }
        let mut hi: Option<usize> = Some(lo);
        if self.eat(b',') {
            hi = None;
            let mut h: usize = 0;
            let mut have_hi = false;
            while let Some(c) = self.peek() {
                if !c.is_ascii_digit() {
                    break;
                }
                h = h * 10 + usize::from(c - b'0');
                have_hi = true;
                self.i += 1;
                if h > MAX_REPEAT {
                    return Err(Error::BadPattern);
                }
            }
            if have_hi {
                hi = Some(h);
            }
        }
        if !have_lo || !self.eat(b'}') {
            self.i = save_i;
            return Ok(());
        }
        if let Some(h) = hi {
            if h < lo {
                return Err(Error::BadPattern);
            }
            if h == 0 {
                self.prog.n = atom_start;
                return Ok(());
            }
        }
        let lazy = self.eat(b'?');

        let unit_len = atom_end - atom_start;
        if unit_len == 0 {
            return Ok(());
        }
        if unit_len > MAX_UNIT {
            return Err(Error::BadPattern);
        }

        let mut unit = [Inst::default(); MAX_UNIT];
        for (k, slot) in unit[..unit_len].iter_mut().enumerate() {
            let mut inst = self.prog.insts[atom_start + k];
            match inst.op {
                Op::Split => {
                    inst.arg -= atom_start as u32;
                    inst.alt -= atom_start as u32;
                }
                Op::Jmp => {
                    inst.arg -= atom_start as u32;
                }
                _ => {}
            }
            *slot = inst;
        }
        self.prog.n = atom_start;

        for _ in 0..lo {
            self.emit_unit(&unit[..unit_len])?;
        }

        if let Some(h) = hi {
            let mut slots = [0usize; MAX_REPEAT];
            let mut n_slots = 0;
            for _ in 0..(h - lo) {
                let at = self.emit(Inst {
                    op: Op::Split,
                    arg: 0,
                    alt: 0,
                })?;
                self.emit_unit(&unit[..unit_len])?;
                if n_slots >= MAX_REPEAT {
                    return Err(Error::BadPattern);
                }
                slots[n_slots] = at;
                n_slots += 1;
            }
            let after = self.prog.n;
            for &at in &slots[..n_slots] {
                self.set_split(at, at + 1, after, lazy);
            }
        } else {
            let split_at = self.emit(Inst {
                op: Op::Split,
                arg: 0,
                alt: 0,
            })?;
            let body = self.prog.n;
            self.emit_unit(&unit[..unit_len])?;
            let _ = self.emit(Inst {
                op: Op::Jmp,
                arg: split_at as u32,
                alt: 0,
            })?;
            self.set_split(split_at, body, self.prog.n, lazy);
        }
        Ok(())
    }

    fn emit_unit(&mut self, unit: &[Inst]) -> Result<(), Error> {
        let base = self.prog.n as u32;
        for &inst0 in unit {
            let mut inst = inst0;
            match inst.op {
                Op::Split => {
                    inst.arg += base;
                    inst.alt += base;
                }
                Op::Jmp => {
                    inst.arg += base;
                }
                _ => {}
            }
            self.emit(inst)?;
        }
        Ok(())
    }

    fn parse_atom(&mut self) -> Result<(), Error> {
        let c = self.peek().ok_or(Error::BadPattern)?;
        match c {
            b'(' => {
                self.i += 1;
                if self.peek() == Some(b'?') {
                    self.i += 1;
                    if !self.eat(b':') {
                        return Err(Error::BadPattern);
                    }
                }
                self.parse_alt()?;
                if !self.eat(b')') {
                    return Err(Error::BadPattern);
                }
            }
            b')' | b'*' | b'+' | b'?' => return Err(Error::BadPattern),
            b'[' => {
                let set = self.parse_class()?;
                let idx = self.add_class(set)?;
                self.emit(Inst {
                    op: Op::Class,
                    arg: idx as u32,
                    alt: 0,
                })?;
            }
            b'.' => {
                self.i += 1;
                self.emit(Inst {
                    op: Op::Any,
                    arg: 0,
                    alt: 0,
                })?;
            }
            b'^' => {
                self.i += 1;
                self.emit(Inst {
                    op: Op::Bol,
                    arg: 0,
                    alt: 0,
                })?;
            }
            b'$' => {
                self.i += 1;
                self.emit(Inst {
                    op: Op::Eol,
                    arg: 0,
                    alt: 0,
                })?;
            }
            b'\\' => {
                self.i += 1;
                self.parse_escape()?;
            }
            _ => {
                self.i += 1;
                let b = fold_byte(c, self.prog.icase);
                self.emit(Inst {
                    op: Op::Char,
                    arg: u32::from(b),
                    alt: 0,
                })?;
            }
        }
        Ok(())
    }

    fn parse_escape(&mut self) -> Result<(), Error> {
        let c = self.peek().ok_or(Error::BadPattern)?;
        self.i += 1;
        match c {
            b'd' | b'D' | b'w' | b'W' | b's' | b'S' => {
                let mut set = ClassSet::default();
                match c {
                    b'd' | b'D' => set.add_digit(),
                    b'w' | b'W' => set.add_word(),
                    _ => set.add_space(),
                }
                if c == b'D' || c == b'W' || c == b'S' {
                    set.negate();
                }
                let idx = self.add_class(set)?;
                self.emit(Inst {
                    op: Op::Class,
                    arg: idx as u32,
                    alt: 0,
                })?;
            }
            b'b' => {
                self.emit(Inst {
                    op: Op::WordBoundary,
                    arg: 0,
                    alt: 0,
                })?;
            }
            b'B' => {
                self.emit(Inst {
                    op: Op::NotWordBoundary,
                    arg: 0,
                    alt: 0,
                })?;
            }
            b'n' => {
                self.emit(Inst {
                    op: Op::Char,
                    arg: u32::from(b'\n'),
                    alt: 0,
                })?;
            }
            b'r' => {
                self.emit(Inst {
                    op: Op::Char,
                    arg: u32::from(b'\r'),
                    alt: 0,
                })?;
            }
            b't' => {
                self.emit(Inst {
                    op: Op::Char,
                    arg: u32::from(b'\t'),
                    alt: 0,
                })?;
            }
            b'0' => {
                self.emit(Inst {
                    op: Op::Char,
                    arg: 0,
                    alt: 0,
                })?;
            }
            b'1'..=b'9' | b'A' | b'Z' | b'z' | b'G' | b'k' | b'p' | b'P' => {
                return Err(Error::BadPattern);
            }
            _ => {
                let b = fold_byte(c, self.prog.icase);
                self.emit(Inst {
                    op: Op::Char,
                    arg: u32::from(b),
                    alt: 0,
                })?;
            }
        }
        Ok(())
    }

    fn parse_class(&mut self) -> Result<ClassSet, Error> {
        self.i += 1; // '['
        let mut set = ClassSet::default();
        let mut negate = false;
        if self.peek() == Some(b'^') {
            negate = true;
            self.i += 1;
        }
        let mut first = true;
        loop {
            let c = self.peek().ok_or(Error::BadPattern)?;
            if c == b']' && !first {
                self.i += 1;
                break;
            }
            first = false;
            self.i += 1;
            let mut lo = c;
            if c == b'\\' {
                let e = self.peek().ok_or(Error::BadPattern)?;
                self.i += 1;
                match e {
                    b'd' => {
                        set.add_digit();
                        continue;
                    }
                    b'D' => {
                        let mut t = ClassSet::default();
                        t.add_digit();
                        t.negate();
                        for b in 0..=255u8 {
                            if t.has(b) {
                                set.add(b);
                            }
                        }
                        continue;
                    }
                    b'w' => {
                        set.add_word();
                        continue;
                    }
                    b'W' => {
                        let mut t = ClassSet::default();
                        t.add_word();
                        t.negate();
                        for b in 0..=255u8 {
                            if t.has(b) {
                                set.add(b);
                            }
                        }
                        continue;
                    }
                    b's' => {
                        set.add_space();
                        continue;
                    }
                    b'S' => {
                        let mut t = ClassSet::default();
                        t.add_space();
                        t.negate();
                        for b in 0..=255u8 {
                            if t.has(b) {
                                set.add(b);
                            }
                        }
                        continue;
                    }
                    b'n' => lo = b'\n',
                    b'r' => lo = b'\r',
                    b't' => lo = b'\t',
                    _ => lo = e,
                }
            }
            if self.peek() == Some(b'-')
                && self.i + 1 < self.pat.len()
                && self.pat[self.i + 1] != b']'
            {
                self.i += 1; // '-'
                let mut hi = self.pat[self.i];
                self.i += 1;
                if hi == b'\\' {
                    let e = self.peek().ok_or(Error::BadPattern)?;
                    self.i += 1;
                    hi = match e {
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        _ => e,
                    };
                }
                if hi < lo {
                    return Err(Error::BadPattern);
                }
                set.add_range(lo, hi);
                if self.prog.icase {
                    set.add_range(lo.to_ascii_lowercase(), hi.to_ascii_lowercase());
                    set.add_range(lo.to_ascii_uppercase(), hi.to_ascii_uppercase());
                }
                continue;
            }
            set.add(lo);
            if self.prog.icase {
                set.add(lo.to_ascii_lowercase());
                set.add(lo.to_ascii_uppercase());
            }
        }
        if negate {
            set.negate();
            set.bits[(b'/' >> 3) as usize] &= !(1u8 << (b'/' & 7));
        }
        Ok(set)
    }
}

#[derive(Clone, Copy, Default)]
struct Thread {
    pc: u32,
    sp: u32,
}

impl Program {
    /// Compiles `pattern`. A leading `(?i)` sets case-insensitive matching.
    pub fn compile(pattern: &[u8]) -> Result<Self, Error> {
        if pattern.is_empty() || pattern.len() > MAX_PATTERN {
            return Err(Error::BadPattern);
        }
        let mut prog = Program::default();
        let mut pat = pattern;
        if let Some(rest) = pat.strip_prefix(b"(?i)") {
            prog.icase = true;
            pat = rest;
            if pat.is_empty() {
                return Err(Error::BadPattern);
            }
        }
        let mut parser = Parser {
            pat,
            i: 0,
            prog: &mut prog,
        };
        parser.parse_alt()?;
        if parser.i != pat.len() {
            return Err(Error::BadPattern);
        }
        parser.emit(Inst {
            op: Op::Match,
            arg: 0,
            alt: 0,
        })?;
        Ok(prog)
    }

    /// True when the pattern matches anywhere in `s`.
    pub fn is_match(&mut self, s: &[u8], budget: &mut usize) -> bool {
        let mut here = (*budget).min(STEP_CAP);
        let before = here;
        let mut start = 0;
        // One backtrack stack per call, reused by every start position:
        // match_at only reads entries it pushed. Zeroing 2 KiB per start
        // position dominated `re:` filters (Zig leaves the stack undefined).
        let mut stack = [Thread::default(); MAX_BACKTRACK];
        let result = loop {
            if self.match_at(s, start, &mut here, &mut stack) {
                break true;
            }
            if here == 0 {
                self.budget_exhausted = true;
                break false;
            }
            if start >= s.len() {
                break false;
            }
            start += 1;
        };
        *budget -= before - here;
        result
    }

    /// Convenience for callers with no shared budget: one `STEP_CAP`'s worth of work.
    pub fn is_match_once(&mut self, s: &[u8]) -> bool {
        let mut budget = STEP_CAP;
        self.is_match(s, &mut budget)
    }

    fn match_at(
        &self,
        s: &[u8],
        start: usize,
        budget: &mut usize,
        stack: &mut [Thread; MAX_BACKTRACK],
    ) -> bool {
        let mut n_stack = 0usize;
        let mut pc = 0u32;
        let mut sp = start as u32;

        loop {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;

            let mut failed = false;
            let inst = self.insts[pc as usize];
            match inst.op {
                Op::Match => return true,
                Op::Char => {
                    let idx = sp as usize;
                    if idx < s.len() && fold_byte(s[idx], self.icase) == (inst.arg as u8) {
                        pc += 1;
                        sp += 1;
                    } else {
                        failed = true;
                    }
                }
                Op::Any => {
                    let idx = sp as usize;
                    if idx < s.len() && s[idx] != b'\n' {
                        pc += 1;
                        sp += 1;
                    } else {
                        failed = true;
                    }
                }
                Op::Class => {
                    let idx = sp as usize;
                    let set = &self.classes[inst.arg as usize];
                    let b = if idx < s.len() { s[idx] } else { 0 };
                    let ok = idx < s.len()
                        && (set.has(b)
                            || (self.icase
                                && (set.has(b.to_ascii_lowercase())
                                    || set.has(b.to_ascii_uppercase()))));
                    if ok {
                        pc += 1;
                        sp += 1;
                    } else {
                        failed = true;
                    }
                }
                Op::Bol => {
                    if sp == 0 {
                        pc += 1;
                    } else {
                        failed = true;
                    }
                }
                Op::Eol => {
                    if (sp as usize) == s.len() {
                        pc += 1;
                    } else {
                        failed = true;
                    }
                }
                Op::WordBoundary | Op::NotWordBoundary => {
                    let idx = sp as usize;
                    let before = idx > 0 && is_word_byte(s[idx - 1]);
                    let after = idx < s.len() && is_word_byte(s[idx]);
                    let at_boundary = before != after;
                    let want = inst.op == Op::WordBoundary;
                    if at_boundary == want {
                        pc += 1;
                    } else {
                        failed = true;
                    }
                }
                Op::Jmp => pc = inst.arg,
                Op::Split => {
                    if n_stack < MAX_BACKTRACK {
                        stack[n_stack] = Thread { pc: inst.alt, sp };
                        n_stack += 1;
                    }
                    pc = inst.arg;
                }
            }

            if failed {
                if n_stack == 0 {
                    return false;
                }
                n_stack -= 1;
                pc = stack[n_stack].pc;
                sp = stack[n_stack].sp;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn regex_literals_anchors_dot() {
        let mut p = Program::compile(b"foo").unwrap();
        assert!(p.is_match_once(b"foo"));
        assert!(p.is_match_once(b"xxfooyy"));
        assert!(!p.is_match_once(b"fo"));

        let mut anchored = Program::compile(b"^tmp").unwrap();
        assert!(anchored.is_match_once(b"tmpfile"));
        assert!(!anchored.is_match_once(b"xtmpfile"));

        let mut tail = Program::compile(b"\\.swift$").unwrap();
        assert!(tail.is_match_once(b"Main.swift"));
        assert!(!tail.is_match_once(b"Main.swift.bak"));

        let mut dot = Program::compile(b"a.c").unwrap();
        assert!(dot.is_match_once(b"abc"));
        assert!(!dot.is_match_once(b"ac"));
    }

    #[test]
    fn regex_quantifiers() {
        let mut star = Program::compile(b"ab*c").unwrap();
        assert!(star.is_match_once(b"ac"));
        assert!(star.is_match_once(b"abbbc"));
        assert!(!star.is_match_once(b"adc"));

        let mut plus = Program::compile(b"^ab+c$").unwrap();
        assert!(!plus.is_match_once(b"ac"));
        assert!(plus.is_match_once(b"abc"));
        assert!(plus.is_match_once(b"abbc"));

        let mut opt = Program::compile(b"^colou?r$").unwrap();
        assert!(opt.is_match_once(b"color"));
        assert!(opt.is_match_once(b"colour"));
        assert!(!opt.is_match_once(b"colouur"));

        let mut counted = Program::compile(b"^a{3}$").unwrap();
        assert!(counted.is_match_once(b"aaa"));
        assert!(!counted.is_match_once(b"aa"));
        assert!(!counted.is_match_once(b"aaaa"));

        let mut range = Program::compile(b"^a{2,4}$").unwrap();
        assert!(!range.is_match_once(b"a"));
        assert!(range.is_match_once(b"aa"));
        assert!(range.is_match_once(b"aaaa"));
        assert!(!range.is_match_once(b"aaaaa"));

        let mut open = Program::compile(b"^a{2,}$").unwrap();
        assert!(!open.is_match_once(b"a"));
        assert!(open.is_match_once(b"aa"));
        assert!(open.is_match_once(b"aaaaaa"));

        let mut zero = Program::compile(b"^ax{0,2}b$").unwrap();
        assert!(zero.is_match_once(b"ab"));
        assert!(zero.is_match_once(b"axb"));
        assert!(zero.is_match_once(b"axxb"));
        assert!(!zero.is_match_once(b"axxxb"));
    }

    #[test]
    fn regex_classes_and_escapes() {
        let mut d = Program::compile(b"invoice-\\d+").unwrap();
        assert!(d.is_match_once(b"invoice-42.pdf"));
        assert!(!d.is_match_once(b"invoice-x.pdf"));

        let mut cls = Program::compile(b"^[a-z_]+\\.rs$").unwrap();
        assert!(cls.is_match_once(b"main_impl.rs"));
        assert!(!cls.is_match_once(b"Main.rs"));

        let mut neg = Program::compile(b"^[^0-9]+$").unwrap();
        assert!(neg.is_match_once(b"abc"));
        assert!(!neg.is_match_once(b"ab1"));

        let mut nosep = Program::compile(b"^[^x]+$").unwrap();
        assert!(!nosep.is_match_once(b"a/b"));

        let mut ws = Program::compile(b"a\\s+b").unwrap();
        assert!(ws.is_match_once(b"a   b"));
        assert!(!ws.is_match_once(b"ab"));

        let mut word = Program::compile(b"\\bcat\\b").unwrap();
        assert!(word.is_match_once(b"the cat sat"));
        assert!(!word.is_match_once(b"concatenate"));
    }

    #[test]
    fn regex_alternation_and_groups() {
        let mut alt = Program::compile(b"^(foo|bar)\\.txt$").unwrap();
        assert!(alt.is_match_once(b"foo.txt"));
        assert!(alt.is_match_once(b"bar.txt"));
        assert!(!alt.is_match_once(b"baz.txt"));

        let mut three = Program::compile(b"^(a|b|c)$").unwrap();
        assert!(three.is_match_once(b"a"));
        assert!(three.is_match_once(b"b"));
        assert!(three.is_match_once(b"c"));
        assert!(!three.is_match_once(b"d"));

        let mut grouped = Program::compile(b"^(ab)+$").unwrap();
        assert!(grouped.is_match_once(b"ab"));
        assert!(grouped.is_match_once(b"ababab"));
        assert!(!grouped.is_match_once(b"aba"));

        let mut noncap = Program::compile(b"^(?:xy)?z$").unwrap();
        assert!(noncap.is_match_once(b"z"));
        assert!(noncap.is_match_once(b"xyz"));
    }

    #[test]
    fn regex_case_insensitive_flag() {
        let mut p = Program::compile(b"(?i)invoice-\\d+").unwrap();
        assert!(p.is_match_once(b"INVOICE-7"));
        assert!(p.is_match_once(b"Invoice-7"));
        let mut cls = Program::compile(b"(?i)^[a-z]+$").unwrap();
        assert!(cls.is_match_once(b"ABC"));
        let mut plain = Program::compile(b"invoice").unwrap();
        assert!(!plain.is_match_once(b"INVOICE"));
    }

    #[test]
    fn regex_rejects_what_it_does_not_support() {
        for bad in [
            b"".as_slice(),
            b"(",
            b")",
            b"a)",
            b"[a-",
            b"*abc",
            b"(?=foo)",
            b"(a)\\1",
            b"a{2,1}",
            b"[z-a]",
            b"a{99}",
        ] {
            assert!(Program::compile(bad).is_err());
        }
        let long = vec![b'a'; MAX_PATTERN + 1];
        assert!(Program::compile(&long).is_err());
    }

    #[test]
    fn regex_pathological_pattern_hits_the_step_cap_instead_of_hanging() {
        let mut p = Program::compile(b"(a+)+$").unwrap();
        let mut s = vec![b'a'; 64];
        s.push(b'b');
        let t0 = Instant::now();
        let hit = p.is_match_once(&s);
        assert!(!hit);
        assert!(p.budget_exhausted);
        assert!(t0.elapsed().as_millis() < 2000);
    }

    #[test]
    fn regex_budget_is_per_call_so_a_later_match_still_works() {
        let mut p = Program::compile(b"(a+)+$").unwrap();
        let mut s = vec![b'a'; 64];
        s.push(b'b');
        let _ = p.is_match_once(&s);
        assert!(p.budget_exhausted);
        assert!(p.is_match_once(b"aaa"));
    }

    #[test]
    fn regex_a_shared_budget_bounds_a_whole_search_not_just_one_record() {
        let mut p = Program::compile(b"(a+)+$").unwrap();
        let mut budget = SEARCH_STEP_CAP;
        let mut s = vec![b'a'; 40];
        s.push(b'b');
        let t0 = Instant::now();
        let mut i = 0;
        while i < 100_000 {
            let _ = p.is_match(&s, &mut budget);
            if budget == 0 {
                break;
            }
            i += 1;
        }
        assert_eq!(0, budget);
        assert!(i < 100_000);
        assert!(t0.elapsed().as_millis() < 5000);
    }
}
