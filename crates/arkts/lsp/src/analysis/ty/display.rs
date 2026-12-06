//! Canonical type display.
//!
//! [`TyInterner::display`] renders a type as a stable, TypeScript-flavored
//! string. The renderer is iterative (explicit task stack), so arbitrarily
//! deep types render without stack overflow — a hard requirement of task
//! N2 ("any construction must not panic").
//!
//! Parenthesization follows a simple precedence scheme so the printed type
//! re-parses to the same shape:
//!
//! | construct       | precedence |
//! |-----------------|------------|
//! | function        | 1          |
//! | union           | 2          |
//! | intersection    | 3          |
//! | array postfix   | 4          |
//! | everything else | 5          |
//!
//! A child is wrapped in parentheses only inside three nesting contexts:
//! as a union member (needs precedence >= 2), as an intersection member
//! (needs >= 3), or as an array element (needs >= 4). All other positions
//! (function params/return, tuple elements, object properties, generic
//! arguments, constraints) are syntactically delimited and never wrapped.
//!
//! The exact spellings are part of the type core's observable contract and
//! are pinned by `tests/analysis/types.rs`; later consumer features (hover,
//! completion) must render through this module instead of re-deriving
//! strings.
//!
//! # Truncation contract
//!
//! Interned types form a DAG: interning merges structurally equal subtrees,
//! so a type graph can reuse one large type many times and render to text of
//! exponential size (a "diamond"). The renderer therefore enforces a byte
//! budget per call and is total:
//!
//! - the appended output never exceeds [`MAX_DISPLAY_LEN`] bytes (the
//!   trailing `…` marker is part of that budget);
//! - room for every open frame's closer is **reserved when the frame is
//!   opened**, so content is only emitted while its enclosing frames can
//!   still be closed. On truncation the renderer writes the pending closers
//!   and the marker; it never has to cut content back, which could split an
//!   already-closed delimiter pair;
//! - a single token larger than the remaining budget contributes only the
//!   longest fitting prefix, cut on a UTF-8 scalar boundary, so rendering
//!   never panics on multi-byte input and stays bounded;
//! - the result is a deterministic function of the type.

use super::{TyData, TyId, TyInterner};

/// Soft byte budget for one rendered type, including the trailing truncation
/// marker when the full rendering would exceed it.
pub const MAX_DISPLAY_LEN: usize = 131_072;

/// Truncation marker appended to an over-budget rendering.
const MARKER: &str = "…";

/// Rendering context of a child type.
#[derive(Clone, Copy)]
enum Ctx {
    /// Root of the printed type; never parenthesizes.
    Top,
    /// Member of a union; parenthesizes functions (intersections bind
    /// tighter; unions are flattened).
    UnionMember,
    /// Member of an intersection; parenthesizes functions and unions.
    IntersectionMember,
    /// Element of `T[]`; parenthesizes functions, unions, intersections.
    ArrayElem,
    /// Syntactically delimited position; never parenthesizes.
    Delimited,
}

impl Ctx {
    fn min_precedence(self) -> u8 {
        match self {
            Ctx::Top | Ctx::Delimited => 1,
            Ctx::UnionMember => 2,
            Ctx::IntersectionMember => 3,
            Ctx::ArrayElem => 4,
        }
    }
}

fn precedence(data: &TyData) -> u8 {
    match data {
        TyData::Function(_) => 1,
        TyData::Union(_) => 2,
        TyData::Intersection(_) => 3,
        TyData::Array(_) => 4,
        _ => 5,
    }
}

/// One pending render step. The stack is processed last-in-first-out, so
/// children push their own tokens in reverse output order.
enum Task {
    /// Structural punctuation. Emitted atomically: a partially written
    /// delimiter could unbalance the output, so it either fits whole or
    /// triggers truncation without being written.
    Punct(&'static str),
    /// Interned text (object property names, formatted literals) that may be
    /// cut on a scalar boundary when it crosses the budget.
    Text(String),
    Ty(TyId, Ctx),
    /// Close the innermost open frame; the closer text lives on the frame.
    Close,
}

/// An open delimiter whose closer is already accounted for in the reserved
/// budget.
struct Frame {
    close: &'static str,
}

/// Budgeted, iterative renderer.
///
/// `out` starts with whatever the caller already had in the buffer and
/// `limit` is the absolute byte length the renderer may reach. The invariant
/// `out.len() + reserved <= content_limit` holds after every step, where
/// `reserved` is the total closer length of the open frames and
/// `content_limit = limit - MARKER.len()`: pending closers and the marker
/// therefore always fit.
struct Renderer<'a> {
    types: &'a TyInterner,
    out: String,
    limit: usize,
    content_limit: usize,
    reserved: usize,
    stack: Vec<Task>,
    frames: Vec<Frame>,
    truncated: bool,
}

impl<'a> Renderer<'a> {
    fn render(types: &'a TyInterner, base: String, limit: usize, id: TyId) -> String {
        let mut renderer = Renderer {
            types,
            out: base,
            limit,
            content_limit: limit.saturating_sub(MARKER.len()),
            reserved: 0,
            stack: Vec::new(),
            frames: Vec::new(),
            truncated: false,
        };
        renderer.stack.push(Task::Ty(id, Ctx::Top));
        while let Some(task) = renderer.stack.pop() {
            match task {
                Task::Punct(text) => {
                    if !renderer.emit_atomic(text) {
                        break;
                    }
                }
                Task::Text(text) => {
                    if !renderer.emit(&text) {
                        break;
                    }
                }
                Task::Ty(id, ctx) => {
                    renderer.write_kind(id, ctx);
                    if renderer.truncated {
                        break;
                    }
                }
                Task::Close => {
                    let close = match renderer.frames.pop() {
                        Some(frame) => frame.close,
                        None => break,
                    };
                    // The closer was reserved at open time, so it fits.
                    renderer.reserved -= close.len();
                    renderer.out.push_str(close);
                }
            }
        }
        renderer.out
    }

    /// Bytes that may still be written before the budget, the pending
    /// closers, and the marker are all accounted for.
    fn room(&self) -> usize {
        self.content_limit
            .saturating_sub(self.out.len())
            .saturating_sub(self.reserved)
    }

    /// Append `text`, cutting it on a scalar boundary when it does not fit.
    /// Returns `false` (after finishing the truncation) when the budget was
    /// reached.
    fn emit(&mut self, text: &str) -> bool {
        if self.truncated {
            return false;
        }
        let room = self.room();
        if text.len() <= room {
            self.out.push_str(text);
            return true;
        }
        let cut = floor_char_boundary(text, room);
        self.out.push_str(&text[..cut]);
        self.finish_truncated();
        false
    }

    /// Append `text` only if it fits whole; never writes a prefix.
    fn emit_atomic(&mut self, text: &str) -> bool {
        if self.truncated {
            return false;
        }
        if text.len() <= self.room() {
            self.out.push_str(text);
            return true;
        }
        self.finish_truncated();
        false
    }

    /// Open a delimiter frame, reserving room for its closer. Returns `false`
    /// without opening anything when the opener and its closer do not fit.
    fn open(&mut self, open: &'static str, close: &'static str) -> bool {
        if self.truncated {
            return false;
        }
        if open.len() + close.len() > self.room() {
            self.finish_truncated();
            return false;
        }
        self.reserved += close.len();
        self.frames.push(Frame { close });
        self.stack.push(Task::Close);
        self.out.push_str(open);
        true
    }

    /// Close the rendering: emit every pending closer and the marker. The
    /// reserve invariant guarantees both fit without cutting content.
    fn finish_truncated(&mut self) {
        if self.truncated {
            return;
        }
        self.truncated = true;
        for frame in self.frames.drain(..).rev() {
            self.out.push_str(frame.close);
        }
        self.out.push_str(MARKER);
        debug_assert!(self.out.len() <= self.limit, "display budget overshoot");
    }

    fn write_kind(&mut self, id: TyId, ctx: Ctx) {
        if self.truncated {
            return;
        }
        let types = self.types;
        types.with_data(id, |data| {
            if precedence(data) < ctx.min_precedence() {
                // The closer sits below this frame's child tasks, so it is
                // emitted after the whole subtree renders.
                if !self.open("(", ")") {
                    return;
                }
            }
            match data {
                TyData::Error => {
                    self.emit_atomic("error");
                }
                TyData::Unknown => {
                    self.emit_atomic("unknown");
                }
                TyData::Never => {
                    self.emit_atomic("never");
                }
                TyData::Void => {
                    self.emit_atomic("void");
                }
                TyData::Null => {
                    self.emit_atomic("null");
                }
                TyData::Undefined => {
                    self.emit_atomic("undefined");
                }
                TyData::Boolean => {
                    self.emit_atomic("boolean");
                }
                TyData::Number => {
                    self.emit_atomic("number");
                }
                TyData::String => {
                    self.emit_atomic("string");
                }
                TyData::BigInt => {
                    self.emit_atomic("bigint");
                }
                TyData::Symbol => {
                    self.emit_atomic("symbol");
                }
                TyData::Object => {
                    self.emit_atomic("object");
                }
                TyData::BoolLiteral(true) => {
                    self.emit_atomic("true");
                }
                TyData::BoolLiteral(false) => {
                    self.emit_atomic("false");
                }
                TyData::NumberLiteral(value) => {
                    let rendered = format!("{value}");
                    self.emit(&rendered);
                }
                TyData::StringLiteral(value) => self.write_quoted(value),
                TyData::BigIntLiteral(value) => {
                    if self.emit(value) {
                        self.emit_atomic("n");
                    }
                }
                TyData::Union(members) => {
                    for (index, member) in members.iter().enumerate().rev() {
                        self.stack.push(Task::Ty(*member, Ctx::UnionMember));
                        if index > 0 {
                            self.stack.push(Task::Punct(" | "));
                        }
                    }
                }
                TyData::Intersection(members) => {
                    for (index, member) in members.iter().enumerate().rev() {
                        self.stack.push(Task::Ty(*member, Ctx::IntersectionMember));
                        if index > 0 {
                            self.stack.push(Task::Punct(" & "));
                        }
                    }
                }
                TyData::Array(elem) => {
                    // `[]` is atomic after the element, so it can never be left
                    // half-written by a cut inside the element.
                    self.stack.push(Task::Punct("[]"));
                    self.stack.push(Task::Ty(*elem, Ctx::ArrayElem));
                }
                TyData::Tuple(fields) => {
                    if !self.open("[", "]") {
                        return;
                    }
                    for (index, field) in fields.iter().enumerate().rev() {
                        if field.optional {
                            self.stack.push(Task::Punct("?"));
                        }
                        self.stack.push(Task::Ty(field.ty, Ctx::Delimited));
                        if index > 0 {
                            self.stack.push(Task::Punct(", "));
                        }
                    }
                }
                TyData::Function(sig) => {
                    // The parameter-list closer is `) => `, emitted before the
                    // return type: the return type sits outside the delimiter
                    // frame, so it is pushed first (popped last, after the
                    // closer).
                    self.stack.push(Task::Ty(sig.ret, Ctx::Delimited));
                    if !self.open("(", ") => ") {
                        return;
                    }
                    for (index, param) in sig.params.iter().enumerate().rev() {
                        // Tasks pop in reverse push order, so the `?` is pushed
                        // before the type (emitted after it) and the `...` after
                        // it (emitted before): `...T?` for a parameter carrying
                        // both markers.
                        if param.optional {
                            self.stack.push(Task::Punct("?"));
                        }
                        self.stack.push(Task::Ty(param.ty, Ctx::Delimited));
                        if param.rest {
                            self.stack.push(Task::Punct("..."));
                        }
                        if index > 0 {
                            self.stack.push(Task::Punct(", "));
                        }
                    }
                }
                TyData::ObjectLiteral(props, index, _, _) => {
                    if props.is_empty() && index.is_empty() {
                        self.emit_atomic("{}");
                    } else {
                        if !self.open("{ ", " }") {
                            return;
                        }
                        // Index signatures print before the properties, the
                        // order the reference uses. The stack pops in source
                        // order, so every list is pushed in reverse.
                        for (position, prop) in props.iter().enumerate().rev() {
                            let slot = index.len() + position;
                            self.stack.push(Task::Ty(prop.ty, Ctx::Delimited));
                            self.stack.push(Task::Punct(": "));
                            if prop.optional {
                                self.stack.push(Task::Punct("?"));
                            }
                            self.stack.push(Task::Text(prop.name.to_string()));
                            if slot > 0 {
                                self.stack.push(Task::Punct("; "));
                            }
                        }
                        // The stack pops in output order, so every piece is
                        // pushed in **reverse**: `[`, the name, `: `, the key,
                        // `]`, `: `, the value — which is
                        // `[k: string]: number`.
                        for (position, signature) in index.iter().enumerate().rev() {
                            self.stack.push(Task::Ty(signature.value, Ctx::Delimited));
                            self.stack.push(Task::Punct(": "));
                            self.stack.push(Task::Punct("]"));
                            self.stack.push(Task::Ty(signature.key, Ctx::Delimited));
                            self.stack.push(Task::Punct(": "));
                            self.stack.push(Task::Text(signature.name.to_string()));
                            self.stack.push(Task::Punct("["));
                            if signature.readonly {
                                self.stack.push(Task::Punct("readonly "));
                            }
                            if position > 0 {
                                self.stack.push(Task::Punct("; "));
                            }
                        }
                    }
                }
                TyData::Reference(reference) => {
                    self.emit(&reference.path);
                    if !reference.args.is_empty() {
                        if !self.open("<", ">") {
                            return;
                        }
                        for (index, arg) in reference.args.iter().enumerate().rev() {
                            self.stack.push(Task::Ty(*arg, Ctx::Delimited));
                            if index > 0 {
                                self.stack.push(Task::Punct(", "));
                            }
                        }
                    }
                }
                TyData::TypeParameter(param) => {
                    if let Some(constraint) = param.constraint {
                        self.stack.push(Task::Ty(constraint, Ctx::Delimited));
                        self.stack.push(Task::Punct(" extends "));
                    }
                    self.emit(&param.name);
                }
            }
        });
    }

    /// Write a string literal in single quotes with minimal escaping. The
    /// quotes are a frame, so a truncated literal keeps a balanced pair.
    fn write_quoted(&mut self, value: &str) {
        if !self.open("'", "'") {
            return;
        }
        for ch in value.chars() {
            if self.truncated {
                return;
            }
            match ch {
                '\\' => {
                    self.emit_atomic("\\\\");
                }
                '\'' => {
                    self.emit_atomic("\\'");
                }
                '\n' => {
                    self.emit_atomic("\\n");
                }
                '\r' => {
                    self.emit_atomic("\\r");
                }
                '\t' => {
                    self.emit_atomic("\\t");
                }
                other => {
                    let mut buffer = [0u8; 4];
                    self.emit(other.encode_utf8(&mut buffer));
                }
            }
        }
    }
}

impl TyInterner {
    /// Render `id` into its canonical display string.
    pub fn display(&self, id: TyId) -> String {
        let mut out = String::new();
        self.write_display(id, &mut out);
        out
    }

    /// Render `id` into an existing buffer without intermediate allocation.
    ///
    /// At most [`MAX_DISPLAY_LEN`] bytes are appended, including the `…`
    /// truncation marker; see the module docs for the frame-balance and
    /// UTF-8 guarantees.
    pub fn write_display(&self, id: TyId, out: &mut String) {
        let limit = out.len().saturating_add(MAX_DISPLAY_LEN);
        *out = Renderer::render(self, std::mem::take(out), limit, id);
    }
}

/// Largest index `<= index` that is a UTF-8 scalar boundary of `text`.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}
