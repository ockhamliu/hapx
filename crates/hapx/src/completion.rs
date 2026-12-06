use std::ffi::OsStr;

use clap_complete::CompletionCandidate;

/// Return the last value supplied for an option in the command line currently
/// being completed. Dynamic completion invokes hapx with the original words,
/// so sibling and global options are available through `std::env::args`.
pub(crate) fn option(long: &str, short: Option<&str>) -> Option<String> {
    let args = std::env::args().collect::<Vec<_>>();
    args.windows(2)
        .rev()
        .find_map(|pair| {
            (pair[0] == long || short.is_some_and(|short| pair[0] == short))
                .then(|| pair[1].clone())
        })
        .or_else(|| {
            args.iter()
                .rev()
                .find_map(|arg| arg.strip_prefix(&format!("{long}=")).map(str::to_owned))
        })
}

/// Filter candidate values by the current typed prefix.
pub(crate) fn complete(
    current: &OsStr,
    values: impl IntoIterator<Item = String>,
) -> Vec<CompletionCandidate> {
    let current = current.to_string_lossy();
    values
        .into_iter()
        .filter(|value| value.starts_with(current.as_ref()))
        .map(CompletionCandidate::new)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(candidates: &[CompletionCandidate]) -> Vec<String> {
        candidates
            .iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn filters_by_prefix_without_reordering_or_deduplicating_candidates() {
        let candidates = complete(
            OsStr::new("entry@"),
            [
                "entry",
                "entry@debug",
                "feature",
                "entry@release",
                "entry@debug",
            ]
            .map(str::to_owned),
        );

        assert_eq!(
            values(&candidates),
            ["entry@debug", "entry@release", "entry@debug"]
        );
        assert!(complete(OsStr::new("missing"), ["entry".to_owned()]).is_empty());
    }

    #[test]
    fn an_empty_prefix_returns_every_candidate_in_input_order() {
        let candidates = complete(OsStr::new(""), ["beta", "alpha"].map(str::to_owned));

        assert_eq!(values(&candidates), ["beta", "alpha"]);
    }
}
