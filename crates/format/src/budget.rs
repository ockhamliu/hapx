//! Budgets, render statistics and structured render errors.
//!
//! # The budget model
//!
//! Rendering is bounded in five independent dimensions; limits are inclusive,
//! so a render whose observed value equals the limit succeeds. Exceeding a
//! limit is a structured [`FormatError`] carrying the limit, the observed value
//! and the statistics collected so far; the renderer never truncates, clips or
//! panics. Apart from the five budgets, one structural error is possible: a
//! [`Doc::text`](crate::Doc::text) leaf that contains a line break, reported as
//! [`FormatErrorKind::TextContainsLineBreak`].

use std::fmt;

/// Limits that bound one render.
///
/// Each field documents what it counts and when it is checked. Limits are
/// inclusive: a render whose observed value equals the limit succeeds.
///
/// ```
/// use hapx_format::FormatBudget;
///
/// let budget = FormatBudget::default();
/// assert_eq!(budget.max_input_bytes, FormatBudget::DEFAULT_MAX_INPUT_BYTES);
/// // Raising a limit never changes a successful render's text; it can only
/// // turn a structured error into a success.
/// let _raised = FormatBudget {
///     max_doc_nodes: budget.max_doc_nodes + 1,
///     ..budget
/// };
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FormatBudget {
    /// Maximum bytes of the document's source image.
    ///
    /// When no source image is attached with
    /// [`Doc::with_source`](crate::Doc::with_source), the literal bytes of all
    /// `text` and `verbatim` leaves are counted instead, so an unattached
    /// document is still bounded. Checked before any layout work.
    pub max_input_bytes: usize,
    /// Maximum UTF-8 bytes of the rendered text.
    ///
    /// Checked before every append, and again while normalising the end.
    pub max_output_bytes: usize,
    /// Maximum number of nodes in the document arena. Checked before any layout
    /// work.
    pub max_doc_nodes: usize,
    /// Maximum nesting depth of the document tree, root included.
    ///
    /// A document consisting of one leaf has depth `1`. The renderer checks
    /// this budget with an explicit work stack, before any recursive-looking
    /// work, so a deeper document fails with this budget instead of exhausting
    /// the call stack.
    pub max_nesting_depth: usize,
    /// Maximum number of node visits performed by flat-fits probes.
    ///
    /// A probe is the renderer's bounded lookahead that decides whether a group
    /// fits on the current line. Documents without groups never probe. Counted
    /// and checked during layout.
    pub max_layout_probe_steps: usize,
}

impl FormatBudget {
    /// Default input-byte budget: 4 MiB of source image.
    pub const DEFAULT_MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
    /// Default output-byte budget: 8 MiB of rendered text.
    pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
    /// Default document-node budget: 200 000 arena nodes.
    pub const DEFAULT_MAX_DOC_NODES: usize = 200_000;
    /// Default nesting-depth budget: 256 nodes on a root-to-leaf path.
    pub const DEFAULT_MAX_NESTING_DEPTH: usize = 256;
    /// Default layout-probe budget: 2 000 000 node visits.
    pub const DEFAULT_MAX_LAYOUT_PROBE_STEPS: usize = 2_000_000;
}

impl Default for FormatBudget {
    fn default() -> Self {
        Self {
            max_input_bytes: Self::DEFAULT_MAX_INPUT_BYTES,
            max_output_bytes: Self::DEFAULT_MAX_OUTPUT_BYTES,
            max_doc_nodes: Self::DEFAULT_MAX_DOC_NODES,
            max_nesting_depth: Self::DEFAULT_MAX_NESTING_DEPTH,
            max_layout_probe_steps: Self::DEFAULT_MAX_LAYOUT_PROBE_STEPS,
        }
    }
}

/// What one render actually did.
///
/// Every field is a measurement, never an estimate. The renderer updates the
/// statistics as it goes, so the copy attached to a [`FormatError`] describes
/// exactly how far the failed render got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RenderStatistics {
    /// Bytes counted against [`FormatBudget::max_input_bytes`].
    pub input_bytes: usize,
    /// UTF-8 bytes of the final rendered text.
    pub output_bytes: usize,
    /// Nodes in the document arena, counted against
    /// [`FormatBudget::max_doc_nodes`].
    pub doc_nodes: usize,
    /// Nodes on the longest root-to-leaf path, counted against
    /// [`FormatBudget::max_nesting_depth`].
    pub max_depth: usize,
    /// Commands the layout loop executed.
    pub layout_steps: usize,
    /// Node visits performed by lookahead probes, counted against
    /// [`FormatBudget::max_layout_probe_steps`].
    pub probe_steps: usize,
    /// Lines in the final rendered text (`0` for an empty document).
    pub lines: usize,
    /// Groups the layout encountered.
    pub groups: usize,
    /// Groups that were rendered in broken mode.
    pub groups_broken: usize,
    /// Lines reported in [`Rendered::degradations`](crate::Rendered::degradations).
    pub degradations: usize,
}

/// A structured render failure.
///
/// The error owns a [`RenderStatistics`] snapshot and no reference to the
/// document, so it is `'static` and can be stored or reported freely. It is
/// never used to signal truncated output: a failed render produces no text at
/// all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormatError {
    kind: FormatErrorKind,
    statistics: RenderStatistics,
}

impl FormatError {
    /// Creates an error from its kind and a statistics snapshot.
    pub(crate) fn new(kind: FormatErrorKind, statistics: RenderStatistics) -> Self {
        Self { kind, statistics }
    }

    /// What went wrong.
    #[must_use]
    pub fn kind(&self) -> FormatErrorKind {
        self.kind
    }

    /// The statistics collected before the failure.
    #[must_use]
    pub fn statistics(&self) -> RenderStatistics {
        self.statistics
    }
}

impl fmt::Display for FormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            FormatErrorKind::InputBytes { limit, observed } => write!(
                formatter,
                "document exceeds the input-byte budget: {observed} > {limit}"
            ),
            FormatErrorKind::OutputBytes { limit, observed } => write!(
                formatter,
                "rendered text exceeds the output-byte budget: {observed} > {limit}"
            ),
            FormatErrorKind::DocNodes { limit, observed } => write!(
                formatter,
                "document exceeds the node budget: {observed} > {limit} nodes"
            ),
            FormatErrorKind::NestingDepth { limit, observed } => write!(
                formatter,
                "document exceeds the nesting-depth budget: {observed} > {limit} levels"
            ),
            FormatErrorKind::LayoutProbeSteps { limit, observed } => write!(
                formatter,
                "layout lookahead exceeds the probe budget: {observed} > {limit} steps"
            ),
            FormatErrorKind::TextContainsLineBreak { node } => write!(
                formatter,
                "text leaf {node} contains a line break; use a verbatim node for multi-line content"
            ),
        }
    }
}

impl std::error::Error for FormatError {}

/// The reason a render failed.
///
/// The five budget variants carry the configured limit and the observed value;
/// the observed value is always strictly greater than the limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FormatErrorKind {
    /// [`FormatBudget::max_input_bytes`] was exceeded.
    InputBytes {
        /// The configured limit.
        limit: usize,
        /// The measured value.
        observed: usize,
    },
    /// [`FormatBudget::max_output_bytes`] was exceeded.
    OutputBytes {
        /// The configured limit.
        limit: usize,
        /// The measured value.
        observed: usize,
    },
    /// [`FormatBudget::max_doc_nodes`] was exceeded.
    DocNodes {
        /// The configured limit.
        limit: usize,
        /// The measured value.
        observed: usize,
    },
    /// [`FormatBudget::max_nesting_depth`] was exceeded.
    NestingDepth {
        /// The configured limit.
        limit: usize,
        /// The measured value.
        observed: usize,
    },
    /// [`FormatBudget::max_layout_probe_steps`] was exceeded.
    LayoutProbeSteps {
        /// The configured limit.
        limit: usize,
        /// The measured value.
        observed: usize,
    },
    /// A [`Doc::text`](crate::Doc::text) leaf contains `\n` or `\r`.
    ///
    /// `node` is the leaf's index in the document arena; it is diagnostic
    /// only and is not stable across document merges.
    TextContainsLineBreak {
        /// Arena index of the offending leaf.
        node: usize,
    },
}

impl FormatErrorKind {
    /// The configured limit, for the budget variants.
    #[must_use]
    pub fn limit(self) -> Option<usize> {
        match self {
            Self::InputBytes { limit, .. }
            | Self::OutputBytes { limit, .. }
            | Self::DocNodes { limit, .. }
            | Self::NestingDepth { limit, .. }
            | Self::LayoutProbeSteps { limit, .. } => Some(limit),
            Self::TextContainsLineBreak { .. } => None,
        }
    }

    /// The observed value, for the budget variants.
    #[must_use]
    pub fn observed(self) -> Option<usize> {
        match self {
            Self::InputBytes { observed, .. }
            | Self::OutputBytes { observed, .. }
            | Self::DocNodes { observed, .. }
            | Self::NestingDepth { observed, .. }
            | Self::LayoutProbeSteps { observed, .. } => Some(observed),
            Self::TextContainsLineBreak { .. } => None,
        }
    }
}
