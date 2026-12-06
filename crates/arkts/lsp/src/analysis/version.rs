//! The model-generation identity every semantic answer may be filed under.
//!
//! A semantic answer is only valid for the frozen inputs it was computed from.
//! The crate already records that fact in several projections — the snapshot's
//! `revision`, the load state of the project table, the structural epoch of the
//! host's dependency index, and the completeness counts of the load — and a
//! reader that invented its own subset produced a second spelling of "same
//! generation"; architecture §30 records the migration and the rule.
//!
//! [`ModelVersion`] is the one value those four axes fold into. Its **only
//! computation point** is `AnalysisSnapshot::model_version`; every consumer
//! either holds that value (the semantics facade) or compares two of them. That
//! rule is machine-checked by `tests/architecture/version_owner.rs`: a struct
//! literal outside this module and the snapshot, or a new `_epoch`/`_generation`
//! field declared outside the recorded owner list, fails the guard.
//!
//! # What equality means
//!
//! Two `ModelVersion`s are equal exactly when the four axes are equal, so a
//! result keyed by one cannot be served for the other. It is **not** a
//! cross-revision-stable ID: an unrelated file edit moves `snapshot`, and two
//! hosts that happened to reach the same counts are still compared on all four
//! axes rather than assumed equal. Cross-revision identity remains a
//! source-map question (`DefSite` plus `DefPath`), never this value.

/// The load state of the project input table, as the model version records it.
///
/// This is the **compact projection** of
/// [`LoadGeneration`](crate::analysis::snapshot::LoadGeneration): the snapshot
/// module maps one to the other when it computes
/// [`ModelVersion`](crate::analysis::version::ModelVersion), so this type does
/// not depend on the snapshot (the version module stays a leaf).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LoadState {
    /// No project load has run on this host.
    NotAttempted,
    /// A load is running and suspended between batches.
    Building,
    /// The last load finished inside its budget.
    Ready,
    /// The last load could not be shown to be the whole project.
    Failed,
    /// The last load observed a cancellation at a checkpoint.
    Cancelled,
}

/// The generation a semantic answer was computed under: the one value that says
/// which frozen inputs an answer may be served for.
///
/// The fields are the four axes; they are public because the guard and the
/// tracing surface read them, and because the value is a plain data record with
/// no invariant beyond "produced by `AnalysisSnapshot::model_version`".
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModelVersion {
    /// The snapshot's `revision`: every document, config and input move bumps
    /// it.
    pub snapshot: u64,
    /// Which generation of the project input table this snapshot answers from.
    pub load: LoadState,
    /// The host's structural epoch (an SDK/project/config surface replacement).
    pub structural: u64,
    /// Digest of the load's completeness counts and flags, not the counts
    /// themselves: any completeness move is a new version, and the version does
    /// not widen with every count the load gains.
    pub inputs: u64,
}

impl ModelVersion {
    /// The version these four axes name.
    ///
    /// The constructor is public only so
    /// `AnalysisSnapshot::model_version` can build the value; a second
    /// construction site is a guard failure, not a style question.
    pub const fn new(snapshot: u64, load: LoadState, structural: u64, inputs: u64) -> ModelVersion {
        ModelVersion {
            snapshot,
            load,
            structural,
            inputs,
        }
    }
}

impl core::fmt::Debug for ModelVersion {
    /// One line with all four axes: a mismatch report has to say which axis
    /// moved, and a derived `Debug` would be the only reader of the fields.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("ModelVersion")
            .field("snapshot", &self.snapshot)
            .field("load", &self.load)
            .field("structural", &self.structural)
            .field("inputs", &self.inputs)
            .finish()
    }
}

/// Fold one input-completeness number or flag into a running digest.
///
/// FNV-1a over the caller's ordered fields. It is a change detector, not a
/// security primitive: the snapshot hashes its completeness counts with it so
/// two loads that differ in any count or flag cannot compare equal.
pub const fn mix_input_digest(digest: u64, value: u64) -> u64 {
    let mut mixed = digest;
    mixed ^= value;
    mixed = mixed.wrapping_mul(0x0000_0100_0000_01b3);
    mixed
}

/// The empty digest [`mix_input_digest`] starts from.
pub const INPUT_DIGEST_SEED: u64 = 0xcbf2_9ce4_8422_2325;
