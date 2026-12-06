//! A bounded ECMAScript regular-expression matcher for JSON Schema `pattern`.
//!
//! # Why this module exists
//!
//! The `regex` crate deliberately refuses look-around (`(?=`, `(?`!), so any
//! schema `pattern` that uses it — the vendor backup schema
//! `^(?!.*/el3/)(?!.*/el4/).*` among them — does not compile there. The schema
//! compiler therefore records it as uncompilable and evaluation reports
//! [`super::compile::SchemaNode::Unknown`]-style inconclusiveness: safe against a
//! false positive, but a *deterministic under-report* — DevEco's own AJV-based
//! validator, which delegates `pattern` to a JS `RegExp`, reports the violation.
//!
//! This module supplies the missing ECMAScript semantics. It is used only as a
//! **fallback** in [`super::compile::Compiler::compile_pattern`]: a pattern is
//! compiled here only when the `regex` crate has already declined it, so routing
//! through this engine can never regress a pattern the `regex` crate already
//! answered. When this engine also cannot honour a construct (look-behind,
//! back-reference, `\p{…}`, a parse error, or an over-budget program), it reports
//! `None` and the pattern degrades to Unknown exactly as before — an unsupported
//! construct is never silently treated as matched, and never reported as a
//! definite violation.
//!
//! # Semantics pinned to ECMAScript (no flags, as `new RegExp(source)`)
//!
//! * Matching is `RegExp.prototype.test`: an unanchored search — the pattern
//!   matches if it succeeds starting at *some* offset. `^` anchors to offset 0,
//!   `$` to the end of input (ECMAScript without the `m` flag does **not** match
//!   `$` before a trailing newline).
//! * The subject and the pattern are handled as sequences of **UTF-16 code
//!   units**, not Unicode code points, so an astral character is two units and
//!   `.` consumes one unit at a time — the difference the acceptance criteria ask
//!   to verify explicitly.
//! * `.` is any code unit that is not a line terminator (`\n`, `\r`, `\u2028`,
//!   `\u2029`). `\d`, `\w`, `\s` and their negations use the ECMAScript
//!   (non-`u`) definitions. Matching is case-sensitive (no `i` flag).
//!
//! # Bounded execution
//!
//! A naive backtracker can take exponential time on a crafted pattern; plain JS
//! `^(a+)+$` against a near-miss takes tens of seconds, and a language-server
//! request must never hang. Every search is bounded by a step budget, a subject
//! length cap, and a nesting/repetition cap fixed at construction, all checked
//! against the same counter. On exceeding any bound the matcher returns
//! [`Look::Exhausted`] rather than a match or a violation, so the caller degrades
//! to Unknown. The bound is a deterministic *work* budget rather than a wall
//! clock: it makes the worst case both small and testable without a timer, which
//! keeps the tests hermetic.

/// A single instruction of the compiled backtracking program. Reaching the end
/// of a program's instruction vector *is* the accept condition; there is no
/// explicit accept instruction.
#[derive(Debug, Clone)]
enum Inst {
    /// Consume one code unit equal to this literal, or backtrack.
    Char(u16),
    /// Consume one code unit in this character class, or backtrack.
    Class(ClassSet),
    /// Consume one non-line-terminator code unit (`.`), or backtrack.
    Any,
    /// Succeed only at offset 0 (`^`); consumes nothing.
    Start,
    /// Succeed only at end of input (`$`); consumes nothing.
    End,
    /// `\b` (`negated = false`) or `\B` (`negated = true`); consumes nothing.
    WordBoundary { negated: bool },
    /// Ordered choice: continue at `first`; on failure retry the saved `second`.
    Split { first: usize, second: usize },
    /// Unconditional jump.
    Jmp(usize),
    /// Look-around over a nested program. `pos` is not advanced either way.
    Look { negated: bool, body: Box<Program> },
}

/// A compiled program: instructions indexed by position, referenced by
/// `Split`/`Jmp` targets and run from index 0.
#[derive(Debug, Clone, Default)]
struct Program {
    code: Vec<Inst>,
}

impl Program {
    fn emit(&mut self, inst: Inst) -> usize {
        let at = self.code.len();
        self.code.push(inst);
        at
    }
}

/// A character class in ECMAScript (non-`u`) terms: an explicit set of UTF-16
/// code-unit ranges, a negation flag, and the three pre-defined categories that
/// may appear inside `[...]`.
#[derive(Debug, Clone, Default)]
struct ClassSet {
    negated: bool,
    ranges: Vec<(u16, u16)>,
    digits: bool,
    non_digits: bool,
    words: bool,
    non_words: bool,
    spaces: bool,
    non_spaces: bool,
}

impl ClassSet {
    fn matches(&self, unit: u16) -> bool {
        // Each class term contributes the set it denotes, and a negated shorthand
        // denotes the complement of that set — so `\s` and `\S` are two different
        // terms and `[\s\S]` is their union (every code unit), not one test
        // gated by two flags. Reading the pair as "is_space" would silently turn
        // the common match-anything-including-newlines idiom into a whitespace
        // class, which is what this used to do.
        let mut inside = self.ranges.iter().any(|&(lo, hi)| unit >= lo && unit <= hi);
        if self.digits && is_digit(unit) {
            inside = true;
        }
        if self.non_digits && !is_digit(unit) {
            inside = true;
        }
        if self.words && is_word(unit) {
            inside = true;
        }
        if self.non_words && !is_word(unit) {
            inside = true;
        }
        if self.spaces && is_space(unit) {
            inside = true;
        }
        if self.non_spaces && !is_space(unit) {
            inside = true;
        }
        inside ^ self.negated
    }
}

/// A code unit as ASCII, or `None` when it is non-ASCII.
///
/// Structural pattern characters (`(`, `[`, `.`, `^`, `$`, `\`, …) are by
/// definition ASCII, so dispatch narrows the UTF-16 unit to a `u8` first. This
/// keeps the `match` arms readable and refuses a non-ASCII unit as a literal.
fn ascii(unit: u16) -> Option<u8> {
    if unit < 0x80 { Some(unit as u8) } else { None }
}

fn is_ascii_digit16(unit: u16) -> bool {
    (0x30..=0x39).contains(&unit)
}

fn is_hex_digit16(unit: u16) -> bool {
    is_ascii_digit16(unit) || (0x41..=0x46).contains(&unit) || (0x61..=0x66).contains(&unit)
}

fn is_digit(unit: u16) -> bool {
    is_ascii_digit16(unit)
}

fn is_word(unit: u16) -> bool {
    is_ascii_digit16(unit)
        || (0x41..=0x5A).contains(&unit)
        || (0x61..=0x7A).contains(&unit)
        || unit == 0x5F
}

/// ECMAScript `\s` in non-`u` mode: the ASCII whitespace set plus the Unicode
/// separators and `BOM` the spec lists.
fn is_space(unit: u16) -> bool {
    matches!(
        unit,
        0x09 | 0x0A | 0x0B | 0x0C | 0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000
            ..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF
    )
}

fn is_line_terminator(unit: u16) -> bool {
    matches!(unit, 0x0A | 0x0D | 0x2028 | 0x2029)
}

/// Structural pattern metacharacters, as UTF-16 code units. Naming them keeps
/// the parser's `match` arms and `eat` calls on `u16` code units legible: a
/// `u16` scrutinee cannot be matched against a `'c' as u16` cast pattern, and
/// bare hex literals in a parser read as noise.
type Unit = u16;
const BAR: Unit = 0x7C;
const CLOSE_PAREN: Unit = 0x29;
const OPEN_BRACE: Unit = 0x7B;
const CLOSE_BRACE: Unit = 0x7D;
const CLOSE_BRACKET: Unit = 0x5D;
const STAR: Unit = 0x2A;
const PLUS: Unit = 0x2B;
const QUESTION: Unit = 0x3F;
const CARET: Unit = 0x5E;
const BACKSLASH: Unit = 0x5C;
const COMMA: Unit = 0x2C;
const DASH: Unit = 0x2D;
const COLON: Unit = 0x3A;
const EQUALS: Unit = 0x3D;
const BANG: Unit = 0x21;
const LESS: Unit = 0x3C;

/// The outcome of a bounded search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    /// The pattern matched somewhere (`RegExp.test` returned `true`).
    Matched,
    /// The pattern definitively did not match within every bound.
    Unmatched,
    /// A budget or cap was hit: no conclusion may be drawn, and the caller must
    /// record the pattern as unevaluable rather than claim either verdict.
    Exhausted,
}

/// The error type reported when a pattern cannot be compiled by this engine.
/// The caller turns any of these into a degradation and keeps the Unknown
/// semantics; none of them is a match decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileError {
    /// The source uses a construct this engine deliberately does not support
    /// (look-behind, a back-reference, `\p{…}`, a named group, an inline flag).
    Unsupported(&'static str),
    /// The source is not a valid ECMAScript pattern.
    Invalid(&'static str),
    /// The source or a repetition exceeded a structural cap.
    OverBudget,
}

/// Execution bounds shared by the whole engine. A value is a *default*; the
/// compile entry points accept an override so tests can force exhaustion.
#[derive(Debug, Clone, Copy)]
pub struct RegexBudget {
    /// Maximum search steps (instruction dispatches) before the verdict is
    /// [`Look::Exhausted`]. Bounds backtracking work independent of wall clock.
    pub max_steps: u64,
    /// Maximum subject length in UTF-16 code units; a longer subject is
    /// unevaluable rather than slow.
    pub max_text_units: usize,
    /// Maximum number of instructions a compiled pattern may grow to; a program
    /// past this is `OverBudget` at compile time.
    pub max_program_len: usize,
    /// Maximum nesting depth of groups/look-around accepted at parse time.
    pub max_depth: usize,
    /// Largest explicit repetition bound (`{m}`, `{m,n}`) expanded; a larger one
    /// is `OverBudget` rather than a giant program.
    pub max_repeat: u32,
}

impl Default for RegexBudget {
    fn default() -> RegexBudget {
        RegexBudget {
            // ~a few hundred microseconds of work at the linear rate the tests
            // measure; large enough that every trusted-schema pattern completes.
            max_steps: 200_000,
            // Subject paths in these schemas are short; 8 KiB of UTF-16 units is
            // far past any real value while keeping the search bounded.
            max_text_units: 8 * 1024,
            max_program_len: 4096,
            max_depth: 64,
            max_repeat: 1000,
        }
    }
}

/// A compiled, bounded ECMAScript pattern.
#[derive(Debug, Clone)]
pub struct EcmaRegex {
    top: Program,
    budget: RegexBudget,
}

impl EcmaRegex {
    /// Compile `source` in ECMAScript semantics (no flags). `Ok` means the
    /// engine understands every construct in the pattern; `Err` means it does
    /// not, and the caller must keep the pattern unevaluable (Unknown).
    pub fn compile(source: &str) -> Result<EcmaRegex, CompileError> {
        EcmaRegex::compile_with(source, RegexBudget::default())
    }

    /// As [`EcmaRegex::compile`], with an explicit budget. Used by tests to
    /// demonstrate that an over-budget search yields [`Look::Exhausted`] and
    /// never a definite match or violation.
    pub fn compile_with(source: &str, budget: RegexBudget) -> Result<EcmaRegex, CompileError> {
        // UTF-16 code units, matching the subject handling so a literal astral
        // character in the pattern compares as its surrogate pair.
        let units: Vec<u16> = source.encode_utf16().collect();
        let mut parser = Parser {
            src: &units,
            pos: 0,
            depth: 0,
            budget,
        };
        let top = parser.parse_alternation()?;
        if parser.pos != units.len() {
            // A stray quantifier or unbalanced bracket reached the top level.
            return Err(CompileError::Invalid("trailing input"));
        }
        if top.code.len() > budget.max_program_len {
            return Err(CompileError::OverBudget);
        }
        Ok(EcmaRegex { top, budget })
    }

    /// Search `text`, bounded by the compile-time budget. Never returns a
    /// definite verdict once a bound is hit.
    pub fn is_match(&self, text: &str) -> Look {
        let units: Vec<u16> = if text.len() > self.budget.max_text_units * 3 {
            // Fast reject: a UTF-8 string longer than 3 bytes/unit cannot be
            // within the code-unit cap, and materialising it would be the cost.
            return Look::Exhausted;
        } else {
            text.encode_utf16().collect()
        };
        if units.len() > self.budget.max_text_units {
            return Look::Exhausted;
        }
        self.search(&units)
    }

    /// Whether the pattern is anchored at offset 0 only (starts with `^`). Used
    /// to skip futile start positions without changing the verdict.
    fn search(&self, units: &[u16]) -> Look {
        let anchored = matches!(self.top.code.first(), Some(Inst::Start));
        let mut run = Run {
            units,
            steps: 0,
            budget: self.budget.max_steps,
            exhausted: false,
        };
        let starts = if anchored { 1 } else { units.len() + 1 };
        for start in 0..starts {
            if run.exhausted {
                return Look::Exhausted;
            }
            if run.exec(&self.top, 0, start).is_some() {
                return Look::Matched;
            }
        }
        if run.exhausted {
            Look::Exhausted
        } else {
            Look::Unmatched
        }
    }
}

/// The shared work counter and subject for one bounded search. Look-around runs
/// draw from the same counter, so the whole search — not just one pass — is
/// bounded.
struct Run<'a> {
    units: &'a [u16],
    steps: u64,
    budget: u64,
    exhausted: bool,
}

impl<'a> Run<'a> {
    fn tick(&mut self) -> bool {
        if self.exhausted {
            return false;
        }
        self.steps += 1;
        if self.steps > self.budget {
            self.exhausted = true;
            return false;
        }
        true
    }

    /// Run `prog` from instruction `ip` at subject offset `pos`, returning the
    /// end offset of the match. Uses an explicit backtracking stack so a long
    /// `.*` iterates rather than recursing; only look-around recurses, and its
    /// depth is bounded by the parse-time nesting cap.
    fn exec(&mut self, prog: &'a Program, ip: usize, pos: usize) -> Option<usize> {
        let mut stack: Vec<(usize, usize)> = Vec::new();
        let mut ip = ip;
        let mut pos = pos;
        loop {
            if !self.tick() {
                return None;
            }
            if ip >= prog.code.len() {
                // Falling off the end of a program *is* the accept condition.
                return Some(pos);
            }
            match &prog.code[ip] {
                Inst::Char(c) => {
                    if pos < self.units.len() && self.units[pos] == *c {
                        ip += 1;
                        pos += 1;
                    } else {
                        match stack.pop() {
                            Some((i, p)) => {
                                ip = i;
                                pos = p;
                            }
                            None => return None,
                        }
                    }
                }
                Inst::Class(cs) => {
                    if pos < self.units.len() && cs.matches(self.units[pos]) {
                        ip += 1;
                        pos += 1;
                    } else {
                        match stack.pop() {
                            Some((i, p)) => {
                                ip = i;
                                pos = p;
                            }
                            None => return None,
                        }
                    }
                }
                Inst::Any => {
                    if pos < self.units.len() && !is_line_terminator(self.units[pos]) {
                        ip += 1;
                        pos += 1;
                    } else {
                        match stack.pop() {
                            Some((i, p)) => {
                                ip = i;
                                pos = p;
                            }
                            None => return None,
                        }
                    }
                }
                Inst::Start => {
                    if pos == 0 {
                        ip += 1;
                    } else {
                        match stack.pop() {
                            Some((i, p)) => {
                                ip = i;
                                pos = p;
                            }
                            None => return None,
                        }
                    }
                }
                Inst::End => {
                    if pos == self.units.len() {
                        ip += 1;
                    } else {
                        match stack.pop() {
                            Some((i, p)) => {
                                ip = i;
                                pos = p;
                            }
                            None => return None,
                        }
                    }
                }
                Inst::WordBoundary { negated } => {
                    let before = pos > 0 && is_word(self.units[pos - 1]);
                    let after = pos < self.units.len() && is_word(self.units[pos]);
                    let at_boundary = before != after;
                    if at_boundary != *negated {
                        ip += 1;
                    } else {
                        match stack.pop() {
                            Some((i, p)) => {
                                ip = i;
                                pos = p;
                            }
                            None => return None,
                        }
                    }
                }
                Inst::Split { first, second } => {
                    stack.push((*second, pos));
                    ip = *first;
                }
                Inst::Jmp(t) => {
                    ip = *t;
                }
                Inst::Look { negated, body } => {
                    // A nested, bounded run that consumes nothing on success.
                    let matched = self.exec(body, 0, pos).is_some();
                    if self.exhausted {
                        return None;
                    }
                    if matched != *negated {
                        ip += 1;
                    } else {
                        match stack.pop() {
                            Some((i, p)) => {
                                ip = i;
                                pos = p;
                            }
                            None => return None,
                        }
                    }
                }
            }
        }
    }
}

/// Recursive-descent parser from ECMAScript pattern units to a [`Program`].
struct Parser<'a> {
    src: &'a [u16],
    pos: usize,
    depth: usize,
    budget: RegexBudget,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u16> {
        self.src.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u16> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn eat(&mut self, c: u16) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_alternation(&mut self) -> Result<Program, CompileError> {
        self.depth += 1;
        if self.depth > self.budget.max_depth {
            return Err(CompileError::OverBudget);
        }
        let mut branches: Vec<Program> = Vec::new();
        loop {
            branches.push(self.parse_sequence()?);
            if !self.eat(BAR) {
                break;
            }
        }
        self.depth -= 1;
        Ok(choose(branches))
    }

    fn parse_sequence(&mut self) -> Result<Program, CompileError> {
        let mut out = Program::default();
        loop {
            match self.peek() {
                None | Some(BAR) | Some(CLOSE_PAREN) => break,
                _ => {
                    let atom = self.parse_atom_with_quantifier()?;
                    // Splice with `append_copied`, not `extend`: an atom's own
                    // `Split`/`Jmp` targets are relative to the atom, so copying
                    // them verbatim into a sequence that already holds earlier
                    // instructions would point them at the earlier instructions.
                    // A quantified atom's loop program carries exactly those
                    // targets, which is why every non-first quantifier has to go
                    // through the remapping path.
                    let start = out.code.len();
                    append_copied(&mut out, &atom, start);
                    if out.code.len() > self.budget.max_program_len {
                        return Err(CompileError::OverBudget);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Parse one quantified atom. A quantifier applies to the preceding atom;
    /// an atom already consumed by a preceding quantifier is a standalone atom
    /// here.
    fn parse_atom_with_quantifier(&mut self) -> Result<Program, CompileError> {
        let atom = self.parse_atom()?;
        match self.peek() {
            Some(q @ (STAR | PLUS | QUESTION)) => {
                self.pos += 1;
                let quant = self.parse_brace_after_single(q)?;
                self.checked_repeat(atom, quant)
            }
            Some(OPEN_BRACE) => {
                // `{...}` only forms a quantifier when it parses as bounds;
                // otherwise a lone `{` is a literal (ECMAScript Annex B treats a
                // malformed brace as a literal `{`).
                let save = self.pos;
                match self.parse_brace() {
                    Some(quant) => self.checked_repeat(atom, quant),
                    None => {
                        self.pos = save;
                        Ok(atom)
                    }
                }
            }
            _ => Ok(atom),
        }
    }

    /// Validate a repetition bound against the budget, then build it. A bound
    /// above `max_repeat`, or a `{m,n}` with `n < m`, refuses the pattern (the
    /// caller keeps it unevaluable) rather than emitting a giant program.
    fn checked_repeat(&self, atom: Program, quant: Quant) -> Result<Program, CompileError> {
        if let Some(max) = quant.max {
            if max < quant.min {
                return Err(CompileError::Invalid("inverted repetition bound"));
            }
            if max > self.budget.max_repeat {
                return Err(CompileError::OverBudget);
            }
        }
        if quant.min > self.budget.max_repeat {
            return Err(CompileError::OverBudget);
        }
        Ok(repeat(atom, quant))
    }

    /// After a single-char quantifier (`*`, `+`, `?`), an optional `?` marks it
    /// lazy. `{...}` cannot follow a single-char quantifier (it becomes a new
    /// atom), so nothing else is consumed here.
    fn parse_brace_after_single(&mut self, single: Unit) -> Result<Quant, CompileError> {
        let greedy = !self.eat(QUESTION);
        Ok(match single {
            STAR => Quant {
                min: 0,
                max: None,
                greedy,
            },
            PLUS => Quant {
                min: 1,
                max: None,
                greedy,
            },
            _ => Quant {
                min: 0,
                max: Some(1),
                greedy,
            },
        })
    }

    fn parse_brace(&mut self) -> Option<Quant> {
        // Assumes peek == '{'. Returns None if it is not a well-formed bound.
        let save = self.pos;
        self.pos += 1; // consume '{'
        let min = self.parse_digits()?;
        let max = if self.eat(COMMA) {
            if self.eat(CLOSE_BRACE) {
                None
            } else {
                let m = self.parse_digits()?;
                if !self.eat(CLOSE_BRACE) {
                    self.pos = save;
                    return None;
                }
                Some(m)
            }
        } else {
            if !self.eat(CLOSE_BRACE) {
                self.pos = save;
                return None;
            }
            Some(min)
        };
        let greedy = !self.eat(QUESTION);
        Some(Quant { min, max, greedy })
    }

    fn parse_digits(&mut self) -> Option<u32> {
        let start = self.pos;
        while let Some(c) = self.peek()
            && is_ascii_digit16(c)
        {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        let text: String = self.src[start..self.pos]
            .iter()
            .map(|&u| u as u8 as char)
            .collect();
        text.parse::<u32>().ok()
    }

    fn parse_atom(&mut self) -> Result<Program, CompileError> {
        let c = self
            .bump()
            .ok_or(CompileError::Invalid("empty group body"))?;
        // Structural metacharacters are all ASCII; a non-ASCII code unit can
        // only be a literal (an astral character arrives as its surrogate pair
        // and becomes two `Char` instructions, ECMAScript's non-`u` behaviour).
        let mut prog = Program::default();
        match ascii(c) {
            Some(b'(') => self.parse_group(),
            Some(b'[') => {
                let set = self.parse_class()?;
                prog.emit(Inst::Class(set));
                Ok(prog)
            }
            Some(b'.') => {
                prog.emit(Inst::Any);
                Ok(prog)
            }
            Some(b'^') => {
                prog.emit(Inst::Start);
                Ok(prog)
            }
            Some(b'$') => {
                prog.emit(Inst::End);
                Ok(prog)
            }
            Some(b'\\') => self.parse_escape(),
            // A quantifier with nothing to quantify is invalid.
            Some(b'*' | b'+' | b'?') => Err(CompileError::Invalid("nothing to repeat")),
            _ => {
                prog.emit(Inst::Char(c));
                Ok(prog)
            }
        }
    }

    fn parse_group(&mut self) -> Result<Program, CompileError> {
        // '(' already consumed. Classify the group prefix.
        if self.eat(QUESTION) {
            if self.eat(COLON) {
                // Non-capturing group.
                let body = self.parse_alternation()?;
                self.expect(CLOSE_PAREN)?;
                Ok(body)
            } else if self.eat(EQUALS) {
                let body = self.parse_alternation()?;
                self.expect(CLOSE_PAREN)?;
                Ok(lookaround(false, body))
            } else if self.eat(BANG) {
                let body = self.parse_alternation()?;
                self.expect(CLOSE_PAREN)?;
                Ok(lookaround(true, body))
            } else if self.eat(LESS) {
                // Either look-behind (`(?<=`, `(?<!`) or a named group
                // (`(?<name>`). None is needed by the trusted schemas, so each is
                // refused rather than guessed at — the safe Unknown outcome.
                self.consume_to_close_paren();
                Err(CompileError::Unsupported("look-behind / named group"))
            } else {
                // Inline flags or other `(?` extensions.
                self.consume_to_close_paren();
                Err(CompileError::Unsupported("group extension"))
            }
        } else {
            // Capturing group. Matching semantics are those of a plain group;
            // no back-reference exists in this engine (see `parse_escape`), so
            // capture indices are irrelevant to the verdict.
            let body = self.parse_alternation()?;
            self.expect(0x29)?;
            Ok(body)
        }
    }

    fn parse_escape(&mut self) -> Result<Program, CompileError> {
        // '\\' already consumed.
        let c = self
            .bump()
            .ok_or(CompileError::Invalid("dangling backslash"))?;
        let inst = match ascii(c) {
            Some(b'd') => Inst::Class(class_shorthand(ClassKind::Digit, false)),
            Some(b'D') => Inst::Class(class_shorthand(ClassKind::Digit, true)),
            Some(b'w') => Inst::Class(class_shorthand(ClassKind::Word, false)),
            Some(b'W') => Inst::Class(class_shorthand(ClassKind::Word, true)),
            Some(b's') => Inst::Class(class_shorthand(ClassKind::Space, false)),
            Some(b'S') => Inst::Class(class_shorthand(ClassKind::Space, true)),
            // `\b` is only reached outside a class here, so it is the word
            // boundary assertion (inside a class `class_primary` reads it as
            // backspace).
            Some(b'b') => Inst::WordBoundary { negated: false },
            Some(b'B') => Inst::WordBoundary { negated: true },
            Some(b'n') => Inst::Char('\n' as Unit),
            Some(b'r') => Inst::Char('\r' as Unit),
            Some(b't') => Inst::Char('\t' as Unit),
            Some(b'f') => Inst::Char('\u{000C}' as Unit),
            Some(b'v') => Inst::Char('\u{000B}' as Unit),
            Some(b'0') => Inst::Char(0),
            Some(b'x') => Inst::Char(self.parse_hex(2)?),
            Some(b'u') => Inst::Char(self.parse_hex(4)?),
            // `\p{...}` Unicode property: unsupported (safe Unknown).
            Some(b'p' | b'P') => {
                return Err(CompileError::Unsupported("unicode property"));
            }
            // A back-reference: unsupported (safe Unknown).
            Some(d) if d.is_ascii_digit() => {
                return Err(CompileError::Unsupported("back-reference"));
            }
            Some(other) if is_identity_escape(other) => Inst::Char(Unit::from(other)),
            Some(_) => return Err(CompileError::Invalid("identity escape")),
            // A non-ASCII code unit after a backslash is an identity escape in
            // ECMAScript; keep it as a literal.
            None => Inst::Char(c),
        };
        let mut prog = Program::default();
        prog.emit(inst);
        Ok(prog)
    }

    fn parse_hex(&mut self, count: usize) -> Result<u16, CompileError> {
        let mut value: u32 = 0;
        for _ in 0..count {
            let c = self
                .peek()
                .filter(|c| is_hex_digit16(*c))
                .ok_or(CompileError::Invalid("bad hex escape"))?;
            value = value * 16 + hex_val(c);
            self.pos += 1;
        }
        Ok(value as u16)
    }

    fn parse_class(&mut self) -> Result<ClassSet, CompileError> {
        // '[' already consumed.
        let mut set = ClassSet::default();
        if self.eat(CARET) {
            set.negated = true;
        }
        let mut first = true;
        loop {
            // A `]` closes the class unless it is the very first member, where
            // ECMAScript treats it as a literal.
            if !first && self.peek() == Some(CLOSE_BRACKET) {
                self.pos += 1;
                break;
            }
            if self.peek().is_none() {
                return Err(CompileError::Invalid("unterminated class"));
            }
            first = false;
            let lo = self.class_primary(&mut set)?;
            let Some(lo) = lo else {
                // A pure category (`\d`, `\w`, `\s`) contributes no range and
                // cannot head one; its effect was already recorded in the set.
                continue;
            };
            // A `-` forms a range only when it is neither the last member nor
            // directly before the closing `]`.
            let ranges_into = self.peek() == Some(DASH)
                && self.src.get(self.pos + 1).is_some()
                && self.src[self.pos + 1] != CLOSE_BRACKET;
            if ranges_into {
                self.pos += 1; // consume '-'
                let hi = self
                    .class_primary(&mut set)?
                    .ok_or(CompileError::Invalid("class range end"))?;
                if hi < lo {
                    return Err(CompileError::Invalid("out-of-order range"));
                }
                set.ranges.push((lo, hi));
            } else {
                set.ranges.push((lo, lo));
            }
        }
        Ok(set)
    }

    /// Read one class member. `Ok(Some(unit))` is a literal code unit (a plain
    /// character or a char escape); `Ok(None)` records a category shorthand
    /// (`\d`, `\w`, `\s`, or a negation) in `set` without adding a literal.
    fn class_primary(&mut self, set: &mut ClassSet) -> Result<Option<u16>, CompileError> {
        let c = self
            .bump()
            .ok_or(CompileError::Invalid("dangling class escape"))?;
        if c != BACKSLASH {
            return Ok(Some(c));
        }
        let e = self
            .bump()
            .ok_or(CompileError::Invalid("dangling class escape"))?;
        match ascii(e) {
            Some(b'd') => {
                set.digits = true;
                Ok(None)
            }
            Some(b'D') => {
                set.non_digits = true;
                Ok(None)
            }
            Some(b'w') => {
                set.words = true;
                Ok(None)
            }
            Some(b'W') => {
                set.non_words = true;
                Ok(None)
            }
            Some(b's') => {
                set.spaces = true;
                Ok(None)
            }
            Some(b'S') => {
                set.non_spaces = true;
                Ok(None)
            }
            Some(b'p' | b'P') => Err(CompileError::Unsupported("unicode property")),
            Some(b'b') => Ok(Some(0x08)), // backspace inside a class
            Some(b'n') => Ok(Some('\n' as u16)),
            Some(b'r') => Ok(Some('\r' as u16)),
            Some(b't') => Ok(Some('\t' as u16)),
            Some(b'f') => Ok(Some('\u{000C}' as u16)),
            Some(b'v') => Ok(Some('\u{000B}' as u16)),
            Some(b'0') => Ok(Some(0)),
            Some(b'x') => self.parse_hex(2).map(Some),
            Some(b'u') => self.parse_hex(4).map(Some),
            Some(d) if d.is_ascii_digit() => Err(CompileError::Unsupported("back-reference")),
            Some(other) if is_identity_escape(other) => Ok(Some(other as u16)),
            Some(_) => Err(CompileError::Invalid("class escape")),
            None => Ok(Some(e)),
        }
    }

    fn expect(&mut self, c: u16) -> Result<(), CompileError> {
        if self.eat(c) {
            Ok(())
        } else {
            Err(CompileError::Invalid("expected )"))
        }
    }

    /// Skip forward to the `)` that closes a construct we are refusing, so the
    /// error path does not depend on parsing what it rejected.
    fn consume_to_close_paren(&mut self) {
        while let Some(c) = self.bump() {
            if c == CLOSE_PAREN {
                break;
            }
        }
    }
}

/// Whether a code unit may follow a backslash as an identity (literal) escape.
/// ECMAScript restricts this; the punctuation set the pattern language uses is
/// covered, plus any non-word character, which is treated as a literal.
fn is_identity_escape(c: u8) -> bool {
    // Keep a conservative, explicit set: everything ASCII punctuation the schema
    // patterns actually use. Anything outside is refused (safe Unknown) rather
    // than guessed.
    let ch = c as char;
    matches!(
        ch,
        '^' | '$'
            | '\\'
            | '.'
            | '+'
            | '?'
            | '('
            | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '|'
            | '*'
            | '/'
            | '-'
            | ','
            | ':'
            | '='
            | '!'
            | '<'
            | '>'
            | '@'
            | '#'
            | '%'
            | '&'
            | '~'
            | '`'
            | '\''
            | '"'
            | ';'
    )
}

struct Quant {
    min: u32,
    max: Option<u32>,
    greedy: bool,
}

/// Concatenate branches with alternation `Split`/`Jmp` plumbing.
fn choose(mut branches: Vec<Program>) -> Program {
    if branches.len() == 1 {
        return branches.pop().expect("one branch");
    }
    // Build a right-leaning chain: Split(b0, Split(b1, b2)).
    let mut rest = branches.into_iter().rev();
    let last = rest.next().expect("at least two");
    let mut acc = last;
    for branch in rest {
        let mut prog = Program::default();
        let split = prog.emit(Inst::Split {
            first: 0,
            second: 0,
        });
        let start_a = prog.code.len();
        // Both branches are complete programs of their own: splice them through
        // the remapping helper so a `Split`/`Jmp` inside a branch keeps pointing
        // at that branch's instructions rather than at this chain's.
        append_copied(&mut prog, &branch, start_a);
        let jmp = prog.emit(Inst::Jmp(0));
        let start_b = prog.code.len();
        append_copied(&mut prog, &acc, start_b);
        prog.code[split] = Inst::Split {
            first: start_a,
            second: start_b,
        };
        prog.code[jmp] = Inst::Jmp(prog.code.len());
        acc = prog;
    }
    acc
}

/// Wrap `atom` in the bounded-repeat program for `quant`: `min` mandatory
/// copies followed by `max - min` optional copies (a single loop when `max` is
/// unbounded). The caller has already refused bounds above the budget, so this
/// always builds a bounded program.
fn repeat(atom: Program, quant: Quant) -> Program {
    let body = atom;
    let mut outer = Program::default();
    // Mandatory copies.
    for _ in 0..quant.min {
        let start = outer.code.len();
        append_copied(&mut outer, &body, start);
    }
    if let Some(max) = quant.max {
        // Bounded: `k` optional iterations, each an independent early-exit.
        // `max` is bound here rather than re-read with `unwrap`, so the check
        // that it exists and the use of its value are the same binding.
        let k = max.saturating_sub(quant.min) as usize;
        let mut exits: Vec<usize> = Vec::with_capacity(k);
        for _ in 0..k {
            let split = outer.emit(Inst::Split {
                first: 0,
                second: 0,
            });
            exits.push(split);
            let body_start = outer.code.len();
            append_copied(&mut outer, &body, body_start);
        }
        let end = outer.code.len();
        for &split in &exits {
            // This split's body begins on the instruction right after it.
            let body_start = split + 1;
            outer.code[split] = if quant.greedy {
                Inst::Split {
                    first: body_start,
                    second: end,
                }
            } else {
                Inst::Split {
                    first: end,
                    second: body_start,
                }
            };
        }
    } else {
        // Unbounded (star/plus tail or `{m,}`): a single loop.
        let split = outer.emit(Inst::Split {
            first: 0,
            second: 0,
        });
        let body_start = outer.code.len();
        append_copied(&mut outer, &body, body_start);
        let back = outer.emit(Inst::Jmp(split));
        let after = outer.code.len();
        outer.code[split] = if quant.greedy {
            Inst::Split {
                first: body_start,
                second: after,
            }
        } else {
            Inst::Split {
                first: after,
                second: body_start,
            }
        };
        outer.code[back] = Inst::Jmp(split);
    }
    outer
}

/// Append a copy of `body` into `out`, remapping branch targets.
fn append_copied(out: &mut Program, body: &Program, _base: usize) {
    let offset = out.code.len();
    for inst in &body.code {
        let remapped = match inst {
            Inst::Split { first, second } => Inst::Split {
                first: first + offset,
                second: second + offset,
            },
            Inst::Jmp(t) => Inst::Jmp(t + offset),
            other => other.clone(),
        };
        out.code.push(remapped);
    }
}

/// A look-around wrapper over a nested program. The nested program is run from
/// index 0 with the same subject and shares the outer search's step budget.
fn lookaround(negated: bool, body: Program) -> Program {
    let mut prog = Program::default();
    prog.emit(Inst::Look {
        negated,
        body: Box::new(body),
    });
    prog
}

/// The three ECMAScript character-class shorthands a bare `\d`/`\w`/`\s` (and
/// their negations) expand to.
enum ClassKind {
    Digit,
    Word,
    Space,
}

/// Build the `ClassSet` for one shorthand, `negated` selecting the complement
/// (`\D`, `\W`, `\S`). `ClassSet::matches` XORs the membership with `negated`,
/// so the positive flag plus negation gives the complement set.
fn class_shorthand(kind: ClassKind, negated: bool) -> ClassSet {
    let mut set = ClassSet {
        negated,
        ..ClassSet::default()
    };
    match kind {
        ClassKind::Digit => set.digits = true,
        ClassKind::Word => set.words = true,
        ClassKind::Space => set.spaces = true,
    }
    set
}

/// The numeric value of an ASCII hex digit code unit.
fn hex_val(c: u16) -> u32 {
    match c {
        0x30..=0x39 => u32::from(c - 0x30),
        0x41..=0x46 => u32::from(c - 0x41) + 10,
        0x61..=0x66 => u32::from(c - 0x61) + 10,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The vendor backup pattern from `backup_config.json`'s `includes.items`.
    const VENDOR: &str = r"^(?!.*/el3/)(?!.*/el4/).*";

    fn matched(pattern: &str, text: &str) -> Look {
        EcmaRegex::compile(pattern)
            .unwrap_or_else(|error| panic!("compile {pattern}: {error:?}"))
            .is_match(text)
    }

    fn assert_true(pattern: &str, text: &str) {
        assert_eq!(
            matched(pattern, text),
            Look::Matched,
            "expected {pattern} to match {text:?}"
        );
    }

    fn assert_false(pattern: &str, text: &str) {
        assert_eq!(
            matched(pattern, text),
            Look::Unmatched,
            "expected {pattern} to reject {text:?}"
        );
    }

    #[test]
    fn the_vendor_backup_pattern_reports_el3_and_el4_and_allows_the_rest() {
        // The exact acceptance example: `{includes:["/storage/el3/private"]}`
        // must reject on the pattern, matching DevEco's AJV `RegExp.test`.
        assert_false(VENDOR, "/storage/el3/private");
        assert_false(VENDOR, "/storage/el4/private");
        assert_false(VENDOR, "storage/el3/private");
        assert_false(VENDOR, "/a/el3/");
        // Allowed paths and boundary fragments.
        assert_true(VENDOR, "/files/a");
        assert_true(VENDOR, "/storage/el2/x");
        assert_true(VENDOR, "/el3"); // needs a trailing slash to count
        assert_true(VENDOR, "");
        // Case-sensitivity agrees with the case-sensitive AJV compilation.
        assert_true(VENDOR, "/A/EL3/B");
    }

    #[test]
    fn negative_and_positive_lookahead() {
        // `RegExp.test` searches, so `(?!a)b` succeeds at offset 1 of "ab" where
        // the lookahead no longer sees an `a` (verified against node `RegExp`).
        assert_true("(?!a)b", "ab");
        assert_true("(?!a)b", "b");
        assert_false("^(?!a)b$", "ab");
        assert_true("(?=a)ab", "ab");
        assert_false("(?=a)ab", "b");
        // A lookahead consumes nothing, but it still has to hold *at its own*
        // position: `^a(?=b)` fails on "ac" because offset 1 is `c`, and `c*`
        // never gets a chance to rescue it (node rejects both).
        assert_false(r"^a(?=b)c*$", "ac");
        assert_false(r"^a(?=b)c*$", "ad");
        assert_true(r"^a(?=b)b$", "ab");
        assert_false(r"^a(?=b)b$", "ac");
    }

    #[test]
    fn anchors_match_ecmascript_without_the_m_flag() {
        assert_false("a$", "a\n"); // `$` is end-of-input only, not before a final newline
        assert_true("a$", "a");
        assert_false("^a", "\na");
        assert_true("^a", "a");
    }

    #[test]
    fn dot_excludes_line_terminators() {
        assert_false("a.b", "a\nb");
        assert_false("a.b", "a\u{2028}b"); // U+2028 is a JS line terminator
        assert_true("a.b", "a b");
    }

    #[test]
    fn dot_operates_on_utf16_units_not_code_points() {
        // A single astral character is two UTF-16 code units, so `.{2}` matches
        // one emoji and `.{4}` matches two, while `.{2}`/`.{3}` fail on the
        // two-emoji subject: the count is code units, not code points. Pinned to
        // `new RegExp(source).test(text)`.
        assert_true("^.{2}$", "\u{1F60D}");
        assert_false("^.{1}$", "\u{1F60D}");
        assert_false("^.{2}$", "\u{1F60D}\u{1F60D}");
        assert_false("^.{3}$", "\u{1F60D}\u{1F60D}");
        assert_true("^.{4}$", "\u{1F60D}\u{1F60D}");
    }

    #[test]
    fn quantifiers_greedy_and_lazy() {
        assert_true("a.*b", "axxxb");
        assert_true("a.*?b", "axxxb");
        assert_false("a.*b", "axxx");
        assert_true("ab*c", "ac");
        assert_true("ab+c", "abbbc");
        assert_false("ab+c", "ac");
        assert_true("a?b", "b");
        assert_true("^a{2,3}$", "aaa");
        assert_false("^a{2,3}$", "aaaa");
        assert_true("^a{2}$", "aa");
        assert_true("^a{1,}$", "aaaaa");
    }

    #[test]
    fn character_classes_and_shorthands() {
        assert_true("^[a-z]+$", "hello");
        assert_false("^[a-z]+$", "Hello");
        assert_true("^[^0-9]+$", "abc");
        assert_true("^\\d+$", "12345");
        assert_false("^\\d+$", "12a45");
        assert_true("^\\w+$", "a_9");
        assert_false("^\\w+$", "a-9");
        assert_true("^\\s$", " ");
        assert_true("^[\\d-]+$", "5-9"); // a literal '-' last in a class
        // A trailing `-` in a class is a literal, so `[a-]` holds both `a` and
        // `-`; node's `new RegExp("^[a-]+$")` accepts each alone and together.
        assert_true("^[a-]+$", "a");
        assert_true("^[a-]+$", "-");
        assert_true("^[a-]+$", "--");
    }

    #[test]
    fn a_class_union_takes_the_set_each_term_denotes() {
        // `[\s\S]` and `[\d\D]` are the match-anything idiom: the union of a
        // shorthand and its own complement is every code unit, and `[^\s\S]` is
        // nothing at all. Reading the pair as one test gated by two flags made
        // `[\s\S]` a whitespace class instead.
        assert_true(r"^[\s\S]+$", "abc");
        assert_true(r"^[\s\S]+$", "a\u{2028}b");
        assert_true(r"^[\d\D]$", "5");
        assert_true(r"^[\w\W]$", "-");
        // `[^\s\S]` denotes the empty set, so it matches nothing — not a
        // space, and not the empty subject either.
        assert_false(r"^[^\s\S]", " ");
        assert_false(r"^[^\s\S]$", "");
        assert_false(r"^[^\s\S]+$", "");
        // A shorthand beside a literal keeps both: `[\d-]` matches either.
        assert_true(r"^[\d-]+$", "5-9");
        assert_true(r"^[a\d]+$", "a5");
        assert_false(r"^[a\d]+$", "b");
        // Negation applies to the union, not to one term.
        assert_false(r"^[^\s\S]*$", "x");
        assert_true(r"^[^x]+$", "ab");
    }

    #[test]
    fn word_boundaries() {
        assert_true(r"\bfoo\b", "a foo bar");
        assert_false(r"\ba\b", "_a_"); // underscore is a word character
        assert_false(r"a\bb", "ab");
        // `\Ba\b` on "cab": `\B` holds between two word characters, but the
        // closing `\b` then fails for the same reason, so node rejects it; with
        // `\B` on both sides it is accepted.
        assert_false(r"\Ba\b", "cab");
        assert_true(r"\Ba\B", "cab");
    }

    #[test]
    fn alternation_and_groups() {
        assert_true("^(cat|dog)$", "cat");
        assert_true("^(cat|dog)$", "dog");
        assert_false("^(cat|dog)$", "cow");
        assert_true("^(?:ab)+$", "abab");
        assert_true("^(a)(b)$", "ab"); // a capture is matched like a plain group

        // Branches that carry their *own* `Split`/`Jmp` targets: a quantifier or
        // a group inside an alternative. Splicing a branch without remapping
        // those targets leaves them pointing at the enclosing chain's
        // instructions, which is why these cases exist alongside the plain ones.
        // Every expectation below is pinned to `node`'s `new RegExp(p).test(t)`.
        assert_true("^(a+|bc)+$", "aaabc");
        assert_false("^(a+|bc)+$", "aaab");
        assert_true("^(x|yy)*$", "xxyy");
        assert_true("^(x|yy)*$", "xyy");
        assert_false("^(x|yy)*$", "xxy");
        assert_true("^(?:(a)|(b))*$", "abab");
        assert_true("^(a{2}|b)+$", "aab");
        assert_false("^(a{2}|b)+$", "aaba");
        // The first branch can consume one unit or two, so the star has to
        // re-enter it with a correctly remapped loop target.
        assert_true("^(aa|a)*$", "aaa");
        assert_false("^(aa|a)*$", "aab");
        assert_true("^((a)|b)+$", "abb");
        // A quantified alternation beside literals, in a longer sequence.
        assert_true("^z+(a+|bc)+zy$", "zzaabczy");
        assert_false("^z+(a+|bc)+zy$", "zzaabcz");
        assert_true("^(?:ab|c)+d$", "abccabd");
    }

    #[test]
    fn escapes_and_literals() {
        assert_true(r"^\/$", "/");
        assert_true(r"^\.$", ".");
        assert_false(r"^.$", ""); // escaped dot is a literal
        assert_true(r"^\x41$", "A");
        assert_true(r"^\u0041$", "A");
        assert_true(r"^a\t$", "a\t");
    }

    #[test]
    fn unsupported_constructs_are_refused_as_errors() {
        // Look-behind, named groups, back-references, Unicode properties and
        // inline-flag extensions all refuse rather than guess (safe Unknown).
        for pattern in [
            r"(?<=a)b",
            r"(?<!a)b",
            r"(?<name>a)",
            r"(a)\1",
            r"\p{L}",
            r"(?i)a",
            r"(unclosed",
            r"[unterminated",
            r"*",
        ] {
            assert!(
                EcmaRegex::compile(pattern).is_err(),
                "{pattern} should refuse to compile"
            );
        }
    }

    #[test]
    fn a_valid_pattern_compiles() {
        assert!(EcmaRegex::compile(VENDOR).is_ok());
    }

    #[test]
    fn deeply_nested_groups_are_refused_rather_than_recursed() {
        // `max_depth` bounds the parser's own recursion: past it the pattern is
        // refused, so no search is ever started on a program the parse could
        // not finish safely.
        let too_deep = format!("{}a{}", "(".repeat(70), ")".repeat(70));
        assert!(matches!(
            EcmaRegex::compile(&too_deep),
            Err(CompileError::OverBudget)
        ));
        // Just inside the cap compiles and answers.
        let allowed = format!("{}a{}", "(".repeat(60), ")".repeat(60));
        let regex = EcmaRegex::compile(&allowed).expect("inside the depth cap");
        assert_eq!(regex.is_match("a"), Look::Matched);
    }

    #[test]
    fn a_program_past_the_instruction_cap_is_refused() {
        // The cap is enforced at two sites — while a sequence grows, and again
        // over the finished program — and the sequence site fires first for every
        // shape, so neutering one alone still refuses. That defence in depth is
        // recorded here rather than claimed as a single-point guard: the probe
        // that proves this boundary disables both sites at once.
        let budget = RegexBudget {
            max_program_len: 16,
            ..RegexBudget::default()
        };
        assert!(matches!(
            EcmaRegex::compile_with("^(a|b|c|d|e|f|g|h|i|j|k|l|m|n|o|p)$", budget),
            Err(CompileError::OverBudget)
        ));
        // The same shape inside the cap compiles.
        assert!(EcmaRegex::compile_with("^(a|b)$", budget).is_ok());
    }

    #[test]
    fn over_budget_repetition_is_refused() {
        // A bound above `max_repeat` refuses rather than emitting a huge program.
        let budget = RegexBudget {
            max_repeat: 8,
            ..RegexBudget::default()
        };
        // Refused by the `min` bound. `{100}` has both bounds at 100, so the
        // `max` check would fire too; the unbounded `{100,}` below is the shape
        // only the `min` check can stop, because it has no `max` to compare.
        assert!(matches!(
            EcmaRegex::compile_with("^a{100}$", budget),
            Err(CompileError::OverBudget)
        ));
        assert!(matches!(
            EcmaRegex::compile_with("^a{100,}$", budget),
            Err(CompileError::OverBudget)
        ));
        // Refused by the `max` bound alone: `{0,100}` asks for no mandatory
        // copy, so only the upper check can stop a 100-iteration expansion.
        assert!(matches!(
            EcmaRegex::compile_with("^a{0,100}$", budget),
            Err(CompileError::OverBudget)
        ));
        // Inside the bound, the same shape compiles and answers.
        let ok = EcmaRegex::compile_with("^a{0,8}$", budget).expect("inside max_repeat");
        assert_eq!(ok.is_match("aaaa"), Look::Matched);
    }

    #[test]
    fn an_inverted_repetition_bound_is_refused_before_any_program_is_built() {
        // `{m,n}` with `n < m` asks `repeat` for a negative number of optional
        // copies. `saturating_sub` would silently turn that into zero, so the
        // bound check refuses it as an invalid source instead of handing back a
        // program whose shape no longer names the rule. Neutering that check lets
        // all three shapes below compile, which is what this test pins.
        for pattern in ["^a{5,2}$", "^ab{3,1}c$", "^(?:xy){2,1}$"] {
            assert!(
                matches!(
                    EcmaRegex::compile(pattern),
                    Err(CompileError::Invalid(reason)) if reason.contains("inverted")
                ),
                "{pattern} must be refused as an inverted repetition bound"
            );
        }
        // A refused compile is a decline, never a verdict: node reads `^a{5,2}$` as
        // the literal `a{5,2}` (Annex B), so the difference is reported by the
        // caller's degradation path rather than by an invented match. The ordered
        // form of the same shape is unaffected.
        let ordered = EcmaRegex::compile("^a{2,5}$").expect("a well-ordered bound compiles");
        assert_eq!(ordered.is_match("aaa"), Look::Matched);
        assert_eq!(ordered.is_match("a"), Look::Unmatched);
    }

    #[test]
    fn a_long_subject_is_unevaluable_not_slow() {
        let budget = RegexBudget {
            max_text_units: 16,
            ..RegexBudget::default()
        };
        let rx = EcmaRegex::compile_with(".", budget).expect("compiles");
        assert_eq!(rx.is_match(&"x".repeat(17)), Look::Exhausted);
        assert_eq!(rx.is_match("x"), Look::Matched);
    }

    #[test]
    fn a_catastrophic_pattern_hits_the_step_budget_instead_of_hanging() {
        // `^(a+)+$` is exponential for a backtracker against a near-miss; JS took
        // ~45s for it. A tiny budget must stop the work and report Exhausted.
        let budget = RegexBudget {
            max_steps: 5_000,
            ..RegexBudget::default()
        };
        let rx = EcmaRegex::compile_with("^(a+)+$", budget).expect("compiles");
        let start = std::time::Instant::now();
        let verdict = rx.is_match(&format!("{}b", "a".repeat(40)));
        let elapsed = start.elapsed();
        assert_eq!(verdict, Look::Exhausted, "budget must bound the search");
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "a bounded search cannot approach a request timeout: {elapsed:?}"
        );
    }

    #[test]
    fn the_default_budget_answers_the_vendor_pattern_quickly_and_definitively() {
        let rx = EcmaRegex::compile(VENDOR).expect("compiles");
        let start = std::time::Instant::now();
        assert_eq!(rx.is_match("/storage/el3/private"), Look::Unmatched);
        assert!(start.elapsed() < std::time::Duration::from_millis(50));
    }

    #[test]
    fn a_lookaround_pattern_with_a_step_budget_reports_inconclusive_not_wrong() {
        // Exhaustion surfaces as `Exhausted`, which the caller maps to no verdict;
        // the two definite verdicts are reserved for conclusive searches.
        let budget = RegexBudget {
            max_steps: 10,
            ..RegexBudget::default()
        };
        let rx = EcmaRegex::compile_with(r"^(?!.*/el3/)(?!.*/el4/).*$", budget).expect("compiles");
        // A subject long enough to exceed ten steps cannot reach a verdict.
        let verdict = rx.is_match("/some/longer/path/el5/file");
        assert_eq!(verdict, Look::Exhausted);
    }
}
