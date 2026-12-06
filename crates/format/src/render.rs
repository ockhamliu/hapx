//! The deterministic layout engine.

use std::fmt;

use crate::budget::{FormatBudget, FormatError, FormatErrorKind, RenderStatistics};
use crate::doc::{Doc, Node, NodeId};
use crate::options::{FormatOptions, IndentStyle};
use crate::result::{Degradation, DegradationKind, Rendered};

/// A reusable document renderer.
///
/// A renderer owns a [`FormatBudget`] and nothing else. `render` takes `&self`,
/// the renderer has no interior mutability, and it never retains the document,
/// so one renderer can be shared across threads:
///
/// ```
/// use std::sync::Arc;
/// use hapx_format::{Doc, FormatOptions, Renderer};
///
/// let renderer = Arc::new(Renderer::default());
/// let document = Doc::text("hello");
/// let options = FormatOptions::default();
///
/// let handles: Vec<_> = (0..4)
///     .map(|_| {
///         let renderer = Arc::clone(&renderer);
///         let document = document.clone();
///         let options = options;
///         std::thread::spawn(move || renderer.render(&document, &options).expect("render").text)
///     })
///     .collect();
///
/// let texts: Vec<String> = handles.into_iter().map(|handle| handle.join().expect("join")).collect();
/// assert!(texts.iter().all(|text| text == "hello\n"));
/// ```
#[derive(Clone, Copy, Debug)]
pub struct Renderer {
    budget: FormatBudget,
}

impl Renderer {
    /// Creates a renderer with explicit budgets.
    ///
    /// See [`FormatBudget`] for the model; every limit is inclusive.
    #[must_use]
    pub fn new(budget: FormatBudget) -> Self {
        Self { budget }
    }

    /// The budgets this renderer enforces.
    #[must_use]
    pub fn budget(&self) -> FormatBudget {
        self.budget
    }

    /// Renders `doc` with `options`.
    ///
    /// The function is pure: it reads no file, consults no environment and has
    /// no side effects. It either returns the complete rendered text or a
    /// structured [`FormatError`]; it never returns partial output.
    ///
    /// # Errors
    ///
    /// Returns [`FormatErrorKind::InputBytes`], [`FormatErrorKind::DocNodes`]
    /// or [`FormatErrorKind::NestingDepth`] before any layout work, and
    /// [`FormatErrorKind::OutputBytes`] or
    /// [`FormatErrorKind::LayoutProbeSteps`] while rendering. A
    /// [`Doc::text`] leaf containing a line break fails with
    /// [`FormatErrorKind::TextContainsLineBreak`].
    pub fn render(&self, doc: &Doc, options: &FormatOptions) -> Result<Rendered, FormatError> {
        let nodes = doc.arena();
        let budget = self.budget;
        let mut statistics = RenderStatistics {
            doc_nodes: nodes.len(),
            ..RenderStatistics::default()
        };

        for (index, node) in nodes.iter().enumerate() {
            if let Node::Text(text) = node
                && text.contains(['\n', '\r'])
            {
                return Err(FormatError::new(
                    FormatErrorKind::TextContainsLineBreak { node: index },
                    statistics,
                ));
            }
        }

        statistics.input_bytes = doc.source().map_or_else(|| literal_bytes(nodes), str::len);
        if statistics.input_bytes > budget.max_input_bytes {
            return Err(FormatError::new(
                FormatErrorKind::InputBytes {
                    limit: budget.max_input_bytes,
                    observed: statistics.input_bytes,
                },
                statistics,
            ));
        }

        if statistics.doc_nodes > budget.max_doc_nodes {
            return Err(FormatError::new(
                FormatErrorKind::DocNodes {
                    limit: budget.max_doc_nodes,
                    observed: statistics.doc_nodes,
                },
                statistics,
            ));
        }

        statistics.max_depth =
            nesting_depth(nodes, doc.root(), budget.max_nesting_depth, &mut statistics)?;
        let breaks = flat_breaks(nodes, doc.root());

        // `FormatOptions` is `Copy`, so the writer can own the value it needs
        // without borrowing the caller's options.
        let mut output = Output::new(*options, budget.max_output_bytes);
        layout(
            nodes,
            &breaks,
            doc.root(),
            options,
            budget,
            &mut output,
            &mut statistics,
        )?;
        let (text, degradations) = output.finish(options.final_newline, &mut statistics)?;
        let changed = doc.source().is_some_and(|source| source != text.as_str());

        Ok(Rendered {
            text,
            changed,
            statistics,
            degradations,
        })
    }
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new(FormatBudget::default())
    }
}

/// The two layout modes a node can be rendered in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Everything on one line: soft lines are spaces, `if_break` takes its flat
    /// branch.
    Flat,
    /// Soft lines break, `if_break` takes its broken branch.
    Break,
}

/// One unit of layout work: a node, the indentation level it is under, and the
/// mode it must be rendered in.
#[derive(Clone, Copy, Debug)]
struct Command {
    indent: usize,
    mode: Mode,
    node: NodeId,
}

/// Computes the maximum number of nodes on a root-to-leaf path.
///
/// The traversal is iterative and checks the depth budget before descending, so
/// a document nested far beyond the budget fails here rather than at some later
/// recursive-looking step.
fn nesting_depth(
    nodes: &[Node],
    root: NodeId,
    limit: usize,
    statistics: &mut RenderStatistics,
) -> Result<usize, FormatError> {
    let mut deepest = 0usize;
    let mut stack = vec![(root, 1usize)];
    let mut violation = None;
    while let Some((node, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        if depth > limit {
            violation = Some(depth);
            break;
        }
        match &nodes[node.index()] {
            Node::Concat(children) => {
                for &child in children.iter() {
                    stack.push((child, depth.saturating_add(1)));
                }
            }
            Node::Group(child) | Node::Indent(child) => {
                stack.push((*child, depth.saturating_add(1)));
            }
            Node::IfBreak { broken, flat } => {
                stack.push((*broken, depth.saturating_add(1)));
                stack.push((*flat, depth.saturating_add(1)));
            }
            Node::Text(_) | Node::Verbatim(_) | Node::SoftLine | Node::HardLine => {}
        }
    }
    statistics.max_depth = deepest;
    if let Some(observed) = violation {
        return Err(FormatError::new(
            FormatErrorKind::NestingDepth { limit, observed },
            *statistics,
        ));
    }
    Ok(deepest)
}

/// For every node, whether its flat projection contains a forced line break.
///
/// A node "breaks" when it contains a hard line, a multi-line verbatim region,
/// or a flat branch of an `if_break` that does. Broken branches are computed
/// too (so their own layout decisions work) but never contribute to the
/// enclosing node's flag: they are only rendered when the group already broke.
fn flat_breaks(nodes: &[Node], root: NodeId) -> Vec<bool> {
    enum Frame {
        Enter(NodeId),
        Exit(NodeId),
    }

    let mut breaks = vec![false; nodes.len()];
    let mut stack = vec![Frame::Enter(root)];
    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Enter(node) => {
                stack.push(Frame::Exit(node));
                match &nodes[node.index()] {
                    Node::Concat(children) => {
                        for &child in children.iter().rev() {
                            stack.push(Frame::Enter(child));
                        }
                    }
                    Node::Group(child) | Node::Indent(child) => stack.push(Frame::Enter(*child)),
                    Node::IfBreak { broken, flat } => {
                        stack.push(Frame::Enter(*broken));
                        stack.push(Frame::Enter(*flat));
                    }
                    Node::Text(_) | Node::Verbatim(_) | Node::SoftLine | Node::HardLine => {}
                }
            }
            Frame::Exit(node) => {
                let breaks_inside = match &nodes[node.index()] {
                    Node::Verbatim(text) => text.contains('\n'),
                    Node::HardLine => true,
                    Node::Concat(children) => children.iter().any(|&child| breaks[child.index()]),
                    Node::Group(child) | Node::Indent(child) => breaks[child.index()],
                    Node::IfBreak { flat, .. } => breaks[flat.index()],
                    Node::Text(_) | Node::SoftLine => false,
                };
                breaks[node.index()] = breaks_inside;
            }
        }
    }
    breaks
}

/// Renders the document into `output`, one explicit work-stack entry at a time.
fn layout(
    nodes: &[Node],
    breaks: &[bool],
    root: NodeId,
    options: &FormatOptions,
    budget: FormatBudget,
    output: &mut Output,
    statistics: &mut RenderStatistics,
) -> Result<(), FormatError> {
    let mut stack = vec![Command {
        indent: 0,
        mode: Mode::Break,
        node: root,
    }];
    while let Some(command) = stack.pop() {
        statistics.layout_steps = statistics.layout_steps.saturating_add(1);
        match &nodes[command.node.index()] {
            Node::Text(text) => output.write_text(text.as_ref(), statistics)?,
            Node::Verbatim(text) => output.write_verbatim(text.as_ref(), statistics)?,
            Node::SoftLine => {
                if command.mode == Mode::Flat {
                    output.write_space(statistics)?;
                } else {
                    output.break_line(command.indent, statistics)?;
                }
            }
            Node::HardLine => output.break_line(command.indent, statistics)?,
            Node::Concat(children) => {
                for &child in children.iter().rev() {
                    stack.push(Command {
                        node: child,
                        ..command
                    });
                }
            }
            Node::Indent(child) => stack.push(Command {
                indent: command.indent.saturating_add(1),
                node: *child,
                ..command
            }),
            Node::Group(child) => {
                statistics.groups = statistics.groups.saturating_add(1);
                let mode = if command.mode == Mode::Flat {
                    Mode::Flat
                } else if breaks[child.index()] {
                    Mode::Break
                } else {
                    let remaining = options.line_width.saturating_sub(output.next_column());
                    let first = Command {
                        indent: command.indent,
                        mode: Mode::Flat,
                        node: *child,
                    };
                    if fits(
                        nodes,
                        budget,
                        statistics,
                        first,
                        &stack,
                        remaining,
                        options.indent_width,
                    )? {
                        Mode::Flat
                    } else {
                        Mode::Break
                    }
                };
                if mode == Mode::Break {
                    statistics.groups_broken = statistics.groups_broken.saturating_add(1);
                }
                stack.push(Command {
                    mode,
                    node: *child,
                    ..command
                });
            }
            Node::IfBreak { broken, flat } => {
                let branch = if command.mode == Mode::Flat {
                    *flat
                } else {
                    *broken
                };
                stack.push(Command {
                    node: branch,
                    ..command
                });
            }
        }
    }
    Ok(())
}

/// Answers whether `first` and the pending stack fit in `remaining` columns.
///
/// This is the classic bounded lookahead: the candidate group and the pending
/// work are measured as if they were rendered flat, so a group that does not
/// fit is broken. The simulation stops at the end of the current line — a hard
/// line, or a soft line whose pending mode is `Break` — or at an
/// unbreakable leaf that does not fit; it never measures into a following line.
/// Every node visit counts against the probe budget, which bounds the total
/// lookahead work of a render.
fn fits(
    nodes: &[Node],
    budget: FormatBudget,
    statistics: &mut RenderStatistics,
    first: Command,
    rest: &[Command],
    remaining: usize,
    tab_width: usize,
) -> Result<bool, FormatError> {
    let mut pending = vec![first];
    let mut rest_index = rest.len();
    let mut remaining = remaining;
    loop {
        let command = if let Some(command) = pending.pop() {
            command
        } else if rest_index > 0 {
            rest_index -= 1;
            rest[rest_index]
        } else {
            return Ok(true);
        };

        statistics.probe_steps = statistics.probe_steps.saturating_add(1);
        if statistics.probe_steps > budget.max_layout_probe_steps {
            return Err(FormatError::new(
                FormatErrorKind::LayoutProbeSteps {
                    limit: budget.max_layout_probe_steps,
                    observed: statistics.probe_steps,
                },
                *statistics,
            ));
        }

        match &nodes[command.node.index()] {
            Node::Text(text) => {
                let width = column_width(text.as_ref(), tab_width);
                if width > remaining {
                    return Ok(false);
                }
                remaining -= width;
            }
            Node::Verbatim(text) => {
                if text.contains('\n') {
                    return Ok(true);
                }
                let width = column_width(text.as_ref(), tab_width);
                if width > remaining {
                    return Ok(false);
                }
                remaining -= width;
            }
            Node::SoftLine => {
                if command.mode == Mode::Break {
                    // A break-mode soft line always ends the current line, so
                    // the measurement stops here: nothing after it can be part
                    // of this line's width.
                    return Ok(true);
                }
                if remaining == 0 {
                    return Ok(false);
                }
                remaining -= 1;
            }
            Node::HardLine => return Ok(true),
            Node::Concat(children) => {
                for &child in children.iter().rev() {
                    pending.push(Command {
                        node: child,
                        ..command
                    });
                }
            }
            Node::Group(child) | Node::Indent(child) => pending.push(Command {
                node: *child,
                ..command
            }),
            Node::IfBreak { flat, .. } => pending.push(Command {
                node: *flat,
                ..command
            }),
        }
    }
}

fn literal_bytes(nodes: &[Node]) -> usize {
    nodes.iter().fold(0usize, |total, node| match node {
        Node::Text(text) | Node::Verbatim(text) => total.saturating_add(text.len()),
        Node::Concat(_)
        | Node::Group(_)
        | Node::Indent(_)
        | Node::SoftLine
        | Node::HardLine
        | Node::IfBreak { .. } => total,
    })
}

/// Width of a single-line string in layout columns.
///
/// Every Unicode scalar value is one column; a tab is as wide as one
/// indentation level, which is what the layout uses for indentation as well.
fn column_width(text: &str, tab_width: usize) -> usize {
    text.chars().fold(0usize, |width, character| {
        width.saturating_add(if character == '\t' { tab_width } else { 1 })
    })
}

impl fmt::Display for DegradationKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnbreakableToken => formatter.write_str("unbreakable token"),
            Self::Verbatim => formatter.write_str("verbatim text"),
            Self::Indentation => formatter.write_str("indentation"),
        }
    }
}

/// The text being built, with the line-ending, indentation and budget rules.
///
/// Line endings are written lazily. A break only records the indentation level
/// it will need; the ending and the indentation are appended with the next
/// content. Two consequences matter:
///
/// * a blank line never carries trailing whitespace, and the last line of a
///   document never ends with indentation;
/// * the text the writer holds at any moment is exactly the final text (plus
///   the optional final newline), so the output-byte budget bounds the final
///   result rather than an intermediate expansion.
struct Output {
    text: String,
    options: FormatOptions,
    max_bytes: usize,
    /// Visual column where the next character will land.
    column: usize,
    /// 1-based line number being written.
    line: usize,
    /// A break is pending; its line ending has not been written yet.
    pending_indent: Option<usize>,
    /// Why the current line first exceeded the width, if it did.
    overflow: Option<DegradationKind>,
    degradations: Vec<Degradation>,
}

impl Output {
    fn new(options: FormatOptions, max_bytes: usize) -> Output {
        Output {
            text: String::new(),
            options,
            max_bytes,
            column: 0,
            line: 1,
            pending_indent: None,
            overflow: None,
            degradations: Vec::new(),
        }
    }

    /// The visual column the next character will occupy.
    ///
    /// While a break is pending the line has not materialised yet, so the
    /// column is the indentation width rather than zero. This is what a group
    /// at the start of an indented line must measure against.
    fn next_column(&self) -> usize {
        self.pending_indent.map_or(self.column, |level| {
            level.saturating_mul(self.options.indent_width)
        })
    }

    /// Fails when appending `additional` bytes would exceed the output budget.
    fn ensure_room(
        &self,
        additional: usize,
        statistics: &RenderStatistics,
    ) -> Result<(), FormatError> {
        let observed = self.text.len().saturating_add(additional);
        if observed > self.max_bytes {
            Err(FormatError::new(
                FormatErrorKind::OutputBytes {
                    limit: self.max_bytes,
                    observed,
                },
                *statistics,
            ))
        } else {
            Ok(())
        }
    }

    fn write_line_ending(&mut self, statistics: &mut RenderStatistics) -> Result<(), FormatError> {
        let ending = self.options.line_ending.as_str();
        self.ensure_room(ending.len(), statistics)?;
        self.text.push_str(ending);
        statistics.output_bytes = self.text.len();
        self.line = self.line.saturating_add(1);
        self.column = 0;
        Ok(())
    }

    fn flush_pending(&mut self, statistics: &mut RenderStatistics) -> Result<(), FormatError> {
        let Some(level) = self.pending_indent.take() else {
            return Ok(());
        };
        self.write_line_ending(statistics)?;
        if level == 0 {
            return Ok(());
        }
        let columns = level.saturating_mul(self.options.indent_width);
        let bytes = match self.options.indent_style {
            IndentStyle::Spaces => columns,
            IndentStyle::Tabs => level,
        };
        self.ensure_room(bytes, statistics)?;
        match self.options.indent_style {
            IndentStyle::Spaces => {
                for _ in 0..bytes {
                    self.text.push(' ');
                }
            }
            IndentStyle::Tabs => {
                for _ in 0..bytes {
                    self.text.push('\t');
                }
            }
        }
        self.column = columns;
        self.note_overflow(DegradationKind::Indentation);
        statistics.output_bytes = self.text.len();
        Ok(())
    }

    fn write_text(
        &mut self,
        text: &str,
        statistics: &mut RenderStatistics,
    ) -> Result<(), FormatError> {
        if text.is_empty() {
            return Ok(());
        }
        self.flush_pending(statistics)?;
        self.ensure_room(text.len(), statistics)?;
        self.text.push_str(text);
        self.column = self
            .column
            .saturating_add(column_width(text, self.options.indent_width));
        self.note_overflow(DegradationKind::UnbreakableToken);
        statistics.output_bytes = self.text.len();
        Ok(())
    }

    fn write_space(&mut self, statistics: &mut RenderStatistics) -> Result<(), FormatError> {
        self.flush_pending(statistics)?;
        self.ensure_room(1, statistics)?;
        self.text.push(' ');
        self.column = self.column.saturating_add(1);
        self.note_overflow(DegradationKind::UnbreakableToken);
        statistics.output_bytes = self.text.len();
        Ok(())
    }

    /// Writes a verbatim region byte-for-byte.
    ///
    /// A pending break's line ending is written first (the region starts on a
    /// new line) but its indentation is dropped: a raw region owns its own
    /// layout. Only `\n` starts a new line; a lone `\r` is content, as it is in
    /// the source text a backend would copy here. A trailing `\r` may become
    /// the first half of a CRLF terminator when the next written byte is `\n`
    /// (from this region, a following verbatim region or the renderer's line
    /// ending); [`Output::finish`] measures degradation columns from the final
    /// text so that absorbed `\r` is not counted twice.
    fn write_verbatim(
        &mut self,
        text: &str,
        statistics: &mut RenderStatistics,
    ) -> Result<(), FormatError> {
        if text.is_empty() {
            return Ok(());
        }
        if self.pending_indent.take().is_some() {
            self.write_line_ending(statistics)?;
        }
        self.ensure_room(text.len(), statistics)?;
        let mut line_start = 0;
        for (index, character) in text.char_indices() {
            if character != '\n' {
                continue;
            }
            let segment = &text[line_start..index];
            let segment = segment.strip_suffix('\r').unwrap_or(segment);
            self.column = self
                .column
                .saturating_add(column_width(segment, self.options.indent_width));
            self.note_overflow(DegradationKind::Verbatim);
            self.finish_line();
            self.line = self.line.saturating_add(1);
            self.column = 0;
            line_start = index.saturating_add(1);
        }
        let tail = &text[line_start..];
        self.column = self
            .column
            .saturating_add(column_width(tail, self.options.indent_width));
        self.note_overflow(DegradationKind::Verbatim);
        self.text.push_str(text);
        statistics.output_bytes = self.text.len();
        Ok(())
    }

    /// Ends the current line and starts a new one at `indent` levels.
    fn break_line(
        &mut self,
        indent: usize,
        statistics: &mut RenderStatistics,
    ) -> Result<(), FormatError> {
        self.finish_line();
        if self.pending_indent.is_some() {
            // A break that follows another break leaves an empty line; write
            // that line's ending now, without indentation.
            self.write_line_ending(statistics)?;
        }
        self.pending_indent = Some(indent);
        Ok(())
    }

    fn finish_line(&mut self) {
        if self.column > self.options.line_width {
            let kind = self.overflow.unwrap_or(DegradationKind::UnbreakableToken);
            self.degradations.push(Degradation {
                kind,
                line: self.line,
                columns: self.column,
            });
        }
        self.overflow = None;
    }

    fn note_overflow(&mut self, kind: DegradationKind) {
        if self.column > self.options.line_width && self.overflow.is_none() {
            self.overflow = Some(kind);
        }
    }

    /// Finishes the text and returns it with the degradations.
    ///
    /// A pending trailing break is dropped, so a document that ends with a hard
    /// line never produces a blank last line. When `final_newline` is set, one
    /// line ending is appended unless the text is empty or already ends with a
    /// line break (which can happen only inside a verbatim region).
    fn finish(
        mut self,
        final_newline: bool,
        statistics: &mut RenderStatistics,
    ) -> Result<(String, Vec<Degradation>), FormatError> {
        self.finish_line();
        self.pending_indent = None;
        let mut text = self.text;
        if final_newline && !text.is_empty() && !text.ends_with('\n') {
            let ending = self.options.line_ending.as_str();
            let observed = text.len().saturating_add(ending.len());
            if observed > self.max_bytes {
                return Err(FormatError::new(
                    FormatErrorKind::OutputBytes {
                        limit: self.max_bytes,
                        observed,
                    },
                    *statistics,
                ));
            }
            text.push_str(ending);
        }

        // `Degradation.columns` is the width of the line as the final text
        // exposes it, not a second accumulator that can drift from the bytes.
        // In particular, a verbatim region ending in `\r` followed by a `\n`
        // line ending forms one CRLF terminator: `str::lines()` strips that
        // `\r`, so it is a line-ending column and must not be counted as
        // content. A lone trailing `\r` (no following `\n`) is content and is
        // counted. Measuring here also drops a degradation for a line that the
        // final text does not have, such as an overflow line whose pending
        // break was discarded at the end of the document.
        let lines = text.lines().collect::<Vec<_>>();
        let mut degradations = self.degradations;
        degradations.retain_mut(|degradation| {
            let Some(line) = lines.get(degradation.line.saturating_sub(1)) else {
                return false;
            };
            let columns = column_width(line, self.options.indent_width);
            if columns > self.options.line_width {
                degradation.columns = columns;
                true
            } else {
                false
            }
        });
        statistics.output_bytes = text.len();
        statistics.lines = if text.is_empty() {
            0
        } else {
            text.matches('\n').count().saturating_add(1)
        };
        statistics.degradations = degradations.len();
        Ok((text, degradations))
    }
}
