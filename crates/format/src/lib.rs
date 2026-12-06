//! A deterministic, IO-free document algebra and renderer shared by hapx
//! formatter backends.
//!
//! This crate is the formatting foundation for the source, configuration and
//! XML backends: it owns how a document is *grouped, indented, broken and
//! budgeted*. The algebra and renderer know nothing about a statement, a path,
//! a language or a style file; the one language model hosted here is the
//! lossless XML backend in [`xml`], which builds [`Doc`] values from raw token
//! slices and keeps the renderer's IO-free, deterministic contract.
//!
//! # The algebra
//!
//! A [`Doc`] is an immutable tree of layout instructions:
//!
//! * [`Doc::text`] — literal, unbreakable text on the current line;
//! * [`Doc::verbatim`] — raw text emitted byte-for-byte (multi-line regions,
//!   template strings, generated fragments);
//! * [`Doc::concat`] — ordered children;
//! * [`Doc::group`] — try the content flat on the current line, otherwise
//!   break it;
//! * [`Doc::indent`] — one more indentation level for every line break inside;
//! * [`Doc::soft_line`] — a space when the enclosing group is flat, a line
//!   break when it is broken;
//! * [`Doc::hard_line`] — always a line break, and it forces every enclosing
//!   group to break;
//! * [`Doc::if_break`] — choose the broken or the flat alternative based on the
//!   enclosing group.
//!
//! Layout is Wadler-style: a group is rendered flat when its flat projection
//! plus the rest of the current line fits in
//! [`FormatOptions::line_width`](crate::FormatOptions::line_width); otherwise it
//! breaks, and nested groups make their own decisions. Width is counted in
//! layout columns — one per Unicode scalar value, with a tab as wide as one
//! indentation level — never in bytes, so the same document and options produce
//! the same text everywhere.
//!
//! A single [`Doc::text`] leaf is never split. When it alone does not fit, the
//! line is allowed to exceed the width and the renderer records a
//! [`Degradation`] instead of splitting the token or silently truncating it.
//!
//! # Options
//!
//! [`FormatOptions`] is the complete style input: indentation style and width,
//! line width, line ending and final newline. There is no style-file discovery,
//! no `--config` and no default that claims to match a sample:
//! [`FormatOptions::default`] is a documented neutral default. The
//! sample-derived defaults belong to the language backends; the XML
//! backend exposes its corpus-fixed options through [`xml::default_options`].
//!
//! # The budget model
//!
//! Every render is bounded by an explicit [`FormatBudget`]:
//!
//! | Budget | Counts |
//! | --- | --- |
//! | [`FormatBudget::max_input_bytes`] | the attached source image, or the literal bytes of the document when no source is attached |
//! | [`FormatBudget::max_output_bytes`] | UTF-8 bytes of the rendered text |
//! | [`FormatBudget::max_doc_nodes`] | nodes in the document arena |
//! | [`FormatBudget::max_nesting_depth`] | nodes on the longest root-to-leaf path |
//! | [`FormatBudget::max_layout_probe_steps`] | node visits performed by fit probes |
//!
//! Limits are inclusive. Exceeding one is a structured [`FormatError`] carrying
//! the limit, the observed value and the statistics collected so far: the
//! renderer never truncates, never clips and never panics. Deeply nested and
//! very large documents fail by budget because the tree is stored in a flat
//! arena and walked with an explicit work stack — no part of a render recurses
//! on the document depth.
//!
//! # Determinism contract
//!
//! For identical `Doc` and `FormatOptions` values the renderer produces
//! byte-identical text and statistics:
//!
//! * the renderer is stateless and holds no interior mutability; `Renderer` is
//!   `Send + Sync` and one value can render concurrently from many threads;
//! * the crate uses **no hash-based container** anywhere: children are ordered
//!   slices and `Vec`s, so no map iteration order can influence layout;
//! * rendering reads nothing from the environment, the filesystem, the clock or
//!   the locale;
//! * the only inputs are the document tree, the options and the budget, and the
//!   budget affects only success versus a structured error, never the text of a
//!   successful render.
//!
//! # No IO and dependency direction
//!
//! The crate has no runtime dependencies. It never depends on `hapx`,
//! `arkts-syntax`, `arkts-format`, `arkts-lsp`, `lsp-types`, DevEco or the
//! filesystem; dependencies point *from* the language backends *to* this crate.
//! Rendering takes a document and returns a [`Rendered`] value. Writing the
//! result to a file, applying an edit or deciding where a file lives is the
//! caller's job.
//!
//! # Example
//!
//! ```
//! use hapx_format::{Doc, FormatOptions, Renderer};
//!
//! let entry = |name: &str| Doc::concat([Doc::text(name), Doc::text(": 0")]);
//! let entries = Doc::concat([
//!     entry("alpha"),
//!     Doc::text(","),
//!     Doc::soft_line(),
//!     entry("beta"),
//! ])
//! .group();
//! let document = Doc::concat([
//!     Doc::text("{"),
//!     Doc::concat([Doc::hard_line(), entries]).indent(),
//!     Doc::hard_line(),
//!     Doc::text("}"),
//! ]);
//!
//! let rendered = Renderer::default()
//!     .render(&document, &FormatOptions::default())
//!     .expect("document is within budget");
//! assert_eq!(rendered.text, "{\n    alpha: 0, beta: 0\n}\n");
//! ```
//!
//! The crate is `no_std`-friendly in spirit but uses `std` for `String`,
//! `Vec` and `Arc`; it performs no IO.

#![deny(missing_docs)]

mod budget;
mod doc;
mod options;
mod render;
mod result;
pub mod xml;

pub use budget::{FormatBudget, FormatError, FormatErrorKind, RenderStatistics};
pub use doc::Doc;
pub use options::{FormatOptions, IndentStyle, LineEnding};
pub use render::Renderer;
pub use result::{Degradation, DegradationKind, Rendered};
