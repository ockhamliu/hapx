//! The bounded same-file `extends` member expansion.

use std::collections::BTreeMap;

use super::model::*;

/// Copy every same-file `extends` base's members under each type, to a
/// fixpoint bounded by [`MAX_AMBIENT_HERITAGE_DEPTH`]: `interface Leaf extends
/// Base` publishes `Leaf.<member>` for each `Base.<member>`. A cycle converges
/// (the member set is finite and deduplicated); a chain still growing at the
/// bound records [`AmbientDiscovery::heritage_truncated`].
pub(super) fn expand_heritage(
    containers: &mut [Container],
    out: &mut Vec<AmbientDeclaration>,
    heritage_truncated: &mut bool,
) {
    let by_name: BTreeMap<String, usize> = containers
        .iter()
        .enumerate()
        .map(|(index, container)| (container.qualified.clone(), index))
        .collect();
    let mut converged = false;
    for _ in 0..MAX_AMBIENT_HERITAGE_DEPTH {
        let mut changed = false;
        for index in 0..containers.len() {
            if containers[index].kind != ContainerKind::Type {
                continue;
            }
            let bases = containers[index].bases.clone();
            for base in bases {
                let Some(base_index) = by_name.get(&base).copied() else {
                    continue;
                };
                let inherited = containers[base_index].members.clone();
                for (member, range) in inherited {
                    let Some(short) = member.strip_prefix(&format!("{base}.")) else {
                        continue;
                    };
                    let qualified = format!("{}.{}", containers[index].qualified, short);
                    if containers[index]
                        .members
                        .iter()
                        .any(|(held, _)| *held == qualified)
                    {
                        continue;
                    }
                    containers[index].members.push((qualified.clone(), range));
                    emit(out, &qualified, "member", range);
                    changed = true;
                }
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        *heritage_truncated = true;
    }
}
