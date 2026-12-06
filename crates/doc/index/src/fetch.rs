use std::time::Duration;

use anyhow::{Context as _, Result};

/// A text fetcher: `fetch(url, verbose)` returns the body of `url`.
///
/// The seam exists so catalog builds can run hermetically against recorded
/// fixtures without reaching the network; [`fetch_text`] is the production
/// implementation.
pub type TextFetcher<'a> = &'a (dyn Fn(&str, bool) -> Result<String> + Sync);

/// Fetch `url` and return its body as text.
///
/// When `verbose` is set, the URL is echoed to stderr before the request.
pub fn fetch_text(url: &str, verbose: bool) -> Result<String> {
    if verbose {
        eprintln!("{url}");
    }
    let response = ureq::get(url)
        .timeout(Duration::from_secs(30))
        .set("User-Agent", "index/0.1")
        .call()
        .with_context(|| format!("cannot fetch {url}"))?;
    response
        .into_string()
        .with_context(|| format!("cannot read body of {url}"))
}

/// Whether a fetch failure is an explicit HTTP 404. Callers that consume an
/// upstream catalog can skip links removed by the publisher while continuing
/// to surface connectivity failures and server errors.
pub fn is_not_found(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ureq::Error>(),
        Some(ureq::Error::Status(404, _))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_only_not_found_statuses() {
        let not_found = anyhow::Error::new(ureq::Error::Status(
            404,
            ureq::Response::new(404, "Not Found", "missing").unwrap(),
        ));
        let unavailable = anyhow::Error::new(ureq::Error::Status(
            503,
            ureq::Response::new(503, "Unavailable", "retry").unwrap(),
        ));

        assert!(is_not_found(&not_found));
        assert!(!is_not_found(&unavailable));
        assert!(!is_not_found(&anyhow::anyhow!("network failed")));
    }
}
