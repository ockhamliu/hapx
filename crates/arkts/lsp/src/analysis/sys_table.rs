//! The load-time half of the trusted SDK system-resource table: discovery,
//! bounded reads, and the audit record.
//!
//! [`crate::resources::sys_table`] owns the table's **rules** — the verified
//! path/digest plan, the budgets and the pure parser. This module owns the
//! **read**: it asks the already-loaded [`SdkModel`] for the SDK's declaration
//! roots, probes the plan's exact relative paths below them through the state
//! owner's [`LoaderIo`], verifies the bytes, and folds the outcome into the
//! frozen [`SysResourceInputs`] the host publishes.
//!
//! # Layering, stated as the split it is
//!
//! Discovery is a lookup on `SdkModel`, not a second walk of the SDK layout:
//! `SdkModel` already resolved the platform base and its declaration roots
//! (`resolution/sdk.rs` is the one owner of that fact), so this loader never
//! re-derives a candidate order and never enumerates an installation looking
//! for a file name. A plan entry is paired with the roots of its own tree (the
//! `openharmony`/`hms` parent, or every root for the legacy single-tree shape),
//! so the HMS entry's bare `sysResource.js` is never probed under the
//! OpenHarmony root. Execution is one bounded loop over `(plan entry, root)`
//! pairs; every failure and every budget is a reason on the published surface,
//! never a silent shortening.
//!
//! # IO is load-time only
//!
//! [`load_sys_table`] is called from the host's publication step, on the state
//! owner thread, exactly once per load. Queries read the frozen
//! `ResourceInputs::sys` and never reach this module, which is what keeps a
//! `sys.*` hover/definition/diagnostic answer at zero provider reads.
//!
//! # What a refusal means
//!
//! Missing, unreadable, over-budget, structurally unparsable and
//! digest-mismatched tables are all **refusals**, and each one records its
//! reason. A refusal never becomes "the system resource does not exist": an
//! attempted-but-refused or short table is `Partial` with those reasons, and
//! only a model with no declaration root at all stays `Missing`. A plan entry
//! whose tree the SDK does not have (an OpenHarmony-only layout has no `hms/`
//! sibling) is *not* a refusal and records nothing: the trees the SDK ships are
//! the trees the table must answer for, and treating an absent tree as a short
//! table would suppress the missing-reference diagnostic forever on such a
//! project. In the `Missing` and `Partial` states `sys_diagnostics` stays
//! silent and completion/hover say the surface is incomplete (see
//! `resources::sys_raw` for the degradation contract owns).

use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::base_db::LoaderIo;
use crate::config_lang::sha256_hex;
use crate::resolution::sdk::SdkModel;
use crate::resources::sys_table::{
    SYS_TABLE_ADAPTER, SYS_TABLE_LICENSE, SYS_TABLE_VERIFIED_IDE, SysTableLimits, SysTableLoad,
    SysTablePlan, SysTableSource, SysTableTree, parse_sys_table,
};
use crate::resources::{
    CONSISTENT_RESOURCE_RELATIVE, ConsistentResources, SysProvenance, SysResourceDecl,
    SysResourceInputs, parse_consistent_resources,
};

/// The declaration roots a plan entry may be read from.
///
/// A plan entry belongs to one tree, and only that tree's declaration root can
/// hold it: the HMS entry's bare `sysResource.js` is not probed under the
/// OpenHarmony root (a same-named file there would be a different tree's file,
/// and accepting or refusing it would both be wrong). `SdkModel` does not label
/// roots, so the tree's SDK directory name is the lookup key.
///
/// The legacy single-tree shape has no `openharmony/` directory (`<base>/ets`
/// is the root itself). When the OpenHarmony entry matches no root, it falls
/// back to every scanned root, which is exactly the old single-root contract;
/// the HMS entry has no such fallback because a root without the `hms` parent
/// is not an HMS tree.
fn candidate_roots<'a>(
    tree: SysTableTree,
    roots: &[&'a std::path::Path],
    scanned: usize,
) -> Vec<&'a std::path::Path> {
    let matching: Vec<&std::path::Path> = roots
        .iter()
        .take(scanned)
        .copied()
        .filter(|root| {
            root.parent()
                .and_then(std::path::Path::file_name)
                .and_then(std::ffi::OsStr::to_str)
                == Some(tree.root_dir())
        })
        .collect();
    if matching.is_empty() && tree == SysTableTree::OpenHarmony {
        roots.iter().take(scanned).copied().collect()
    } else {
        matching
    }
}

/// Read and publish the trusted SDK system-resource table.
///
/// See the module docs for the layering and the refusal contract. The result's
/// `inputs` is `None` only when the model has no declaration root (the honest
/// `Missing` state); an attempted load is `Some`, with every budget that
/// tripped and every table that was refused carried in `degraded`.
pub fn load_sys_table(
    sdk: &SdkModel,
    io: &dyn LoaderIo,
    plan: &SysTablePlan,
    limits: &SysTableLimits,
) -> SysTableLoad {
    let roots = sdk.declaration_roots();
    if roots.is_empty() {
        // No SDK surface is the normal state of a machine without an SDK; the
        // `Missing` degradation the queries already own says so, and a warning
        // line per load would be noise rather than evidence.
        return SysTableLoad::unpublished();
    }
    let (consistent_resources, consistent_warning) = load_consistent_resources(&roots, io, limits);

    let provenance = SysProvenance {
        sdk: sdk.identity().to_string(),
        api: sdk.compile_sdk_level(),
    };
    let mut reasons: Vec<String> = Vec::new();
    let mut sources: Vec<SysTableSource> = Vec::new();
    let mut declarations: Vec<SysResourceDecl> = Vec::new();
    let mut tables = 0usize;
    let mut stopped = false;

    let scanned = roots.len().min(limits.max_roots);
    if roots.len() > limits.max_roots {
        reasons.push(format!(
            "stopped scanning the SDK layout at the {} declaration-root budget; the table may be short",
            limits.max_roots
        ));
    }

    for entry in plan.entries() {
        if stopped {
            break;
        }
        let candidates = candidate_roots(entry.tree, &roots, scanned);
        // A tree this SDK does not have at all is **not** a short table: an
        // OpenHarmony-only layout (no `hms/` sibling) has no HMS declaration
        // root, and refusing its absent table would make every such project's
        // `sys` surface `Partial` forever — suppressing the missing-reference
        // diagnostic the complete OpenHarmony table has earned. The entry is
        // asked for exactly when its tree exists; when every tree is missing
        // the load publishes nothing and stays the honest `Missing`.
        if candidates.is_empty() {
            continue;
        }
        let mut found = false;
        for root in candidates {
            let path = root.join(entry.relative);
            if let Some(size) = io.file_size(&path)
                && size > limits.max_file_bytes
            {
                reasons.push(format!(
                    "{}: {size} bytes is over the {}-byte table budget; the table was not read",
                    path.display(),
                    limits.max_file_bytes
                ));
                found = true;
                break;
            }
            if tables >= limits.max_tables {
                reasons.push(format!(
                    "stopped at the {} table budget; the surface may be short",
                    limits.max_tables
                ));
                stopped = true;
                break;
            }
            let text = match io.read_text(&path) {
                Ok(text) => text,
                // A root that does not ship this tree's table is asked once and
                // then left alone: the plan names a path, it does not promise
                // every root holds one.
                Err(error) if error.is_not_found() => continue,
                Err(error) => {
                    reasons.push(format!(
                        "{}: {error}; the table was not published",
                        path.display()
                    ));
                    found = true;
                    break;
                }
            };
            found = true;
            tables += 1;
            if text.len() as u64 > limits.max_file_bytes {
                reasons.push(format!(
                    "{}: {} bytes is over the {}-byte table budget; the table was not read",
                    path.display(),
                    text.len(),
                    limits.max_file_bytes
                ));
                break;
            }
            let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
            let digest = sha256_hex(&digest);
            if digest != entry.expected_sha256 {
                reasons.push(format!(
                    "{}: SHA-256 {digest} is not the verified {} for `{}`; the table was not published",
                    path.display(),
                    entry.expected_sha256,
                    entry.relative
                ));
                break;
            }
            match parse_sys_table(&text, &path, &provenance) {
                Ok(parsed) => {
                    sources.push(SysTableSource {
                        tree: entry.tree,
                        file: path.clone(),
                        relative: entry.relative,
                        sdk: provenance.sdk.clone(),
                        api: provenance.api,
                        sha256: digest,
                        verified_ide: SYS_TABLE_VERIFIED_IDE,
                        adapter: SYS_TABLE_ADAPTER,
                        license: SYS_TABLE_LICENSE,
                        text: text.clone(),
                    });
                    let room = limits.max_declarations.saturating_sub(declarations.len());
                    if parsed.len() > room {
                        declarations.extend(parsed.into_iter().take(room));
                        reasons.push(format!(
                            "stopped at the {} system-resource declaration budget; the surface may be short",
                            limits.max_declarations
                        ));
                        stopped = true;
                    } else {
                        declarations.extend(parsed);
                    }
                }
                Err(reason) => reasons.push(format!(
                    "{}: {reason}; the table was not published",
                    path.display()
                )),
            }
            break;
        }
        if !found && !stopped {
            reasons.push(format!(
                "the SDK ships no table at `{}`; the surface may be short",
                entry.relative
            ));
        }
    }

    // A surface that was *attempted* is never silently reduced to `Missing`:
    // `Missing` says "no SDK surface was published", while a refused or short
    // table is a `Partial` answer whose reasons belong in the very inputs a
    // query reads. Publishing an empty declaration list with those reasons is
    // what makes a digest mismatch, a missing file or a budget observable in
    // completion's `is_incomplete` and hover's `degraded` — and it keeps the
    // missing-reference diagnostic silent, because `Partial` may not claim
    // absence. Only the no-SDK state (no declaration root at all) stays
    // `Missing`, which is the honest state reserved for it.
    if sources.is_empty() && reasons.is_empty() {
        let warnings = consistent_warning.into_iter().collect();
        return SysTableLoad {
            inputs: None,
            sources,
            warnings,
            consistent_resources,
        };
    }
    if declarations.is_empty() {
        reasons.push(
            "no verified system-resource declaration was published; the surface may be short"
                .to_string(),
        );
    }
    let mut warnings = reasons.clone();
    warnings.extend(consistent_warning);
    SysTableLoad {
        inputs: Some(SysResourceInputs {
            provenance,
            declarations,
            degraded: reasons.clone(),
        }),
        sources,
        warnings,
        consistent_resources,
    }
}

fn load_consistent_resources(
    roots: &[&std::path::Path],
    io: &dyn LoaderIo,
    limits: &SysTableLimits,
) -> (Arc<ConsistentResources>, Option<String>) {
    let scanned = roots.len().min(limits.max_roots);
    for root in candidate_roots(SysTableTree::OpenHarmony, roots, scanned) {
        let path = root.join(CONSISTENT_RESOURCE_RELATIVE);
        if let Some(size) = io.file_size(&path)
            && size > limits.max_file_bytes
        {
            return (
                Arc::new(ConsistentResources::empty()),
                Some(format!(
                    "{}: {size} bytes is over the {}-byte UI-consistency table budget; the table was not read",
                    path.display(),
                    limits.max_file_bytes
                )),
            );
        }
        let text = match io.read_text(&path) {
            Ok(text) => text,
            Err(error) if error.is_not_found() => continue,
            Err(error) => {
                return (
                    Arc::new(ConsistentResources::empty()),
                    Some(format!(
                        "{}: {error}; the UI-consistency table was not published",
                        path.display()
                    )),
                );
            }
        };
        if text.len() as u64 > limits.max_file_bytes {
            return (
                Arc::new(ConsistentResources::empty()),
                Some(format!(
                    "{}: {} bytes is over the {}-byte UI-consistency table budget; the table was not read",
                    path.display(),
                    text.len(),
                    limits.max_file_bytes
                )),
            );
        }
        let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
        return (
            Arc::new(parse_consistent_resources(
                &text,
                &path,
                sha256_hex(&digest),
            )),
            None,
        );
    }
    (Arc::new(ConsistentResources::empty()), None)
}
