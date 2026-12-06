mod browse;
mod page;
mod search;
mod sync;
#[cfg(test)]
mod testing;

use std::ffi::OsStr;

use anyhow::{Result, anyhow};
use clap::{Args, Subcommand};
use clap_complete::{ArgValueCompleter, CompletionCandidate};

use crate::{cli::JsonArgs, completion::complete, context::Context, doc, output};

use browse::{list, print_tree};
use page::{fetch, info};
use search::search;
use sync::{load_catalog, sync};

fn complete_doc_path(current: &OsStr) -> Vec<CompletionCandidate> {
    let Ok(Some(tree)) = doc::DocTree::load() else {
        return Vec::new();
    };
    let Ok(store) = crate::doc_index::DocumentStore::discover() else {
        return Vec::new();
    };
    let values = complete_doc_path_values(&tree, &current.to_string_lossy(), &store);
    complete(current, values)
}

fn complete_doc_path_values(
    tree: &crate::doc::DocTree,
    current: &str,
    store: &crate::doc_index::DocumentStore,
) -> Vec<String> {
    let mut resolver = |url: &str| {
        store
            .read_page(url)?
            .ok_or_else(|| anyhow!("documentation page is not cached"))
    };
    crate::doc::complete_paths_fetch(tree, current, &mut resolver)
}

fn parse_positive_usize(value: &str) -> std::result::Result<usize, String> {
    value
        .parse::<usize>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or_else(|| "must be a positive integer".to_owned())
}

fn download(context: &Context) -> impl Fn(&str, bool) -> Result<String> + '_ {
    move |url, verbose| context.fetch_text(url, verbose)
}

pub fn handle(args: DocArgs, context: &Context) -> Result<()> {
    let command = match args.command {
        DocCommand::Sync(args) => return sync(args, context),
        command => command,
    };
    let tree = load_catalog(context)?;
    let output = match command {
        DocCommand::List(args) => {
            let mut resolver =
                |url: &str| doc::fetch_page(url, context.verbose, false, &download(context));
            list(&tree, args, &mut resolver)?
        }
        DocCommand::Tree(args) => {
            print_tree(&tree, args, context)?;
            return Ok(());
        }
        DocCommand::Info(args) => {
            let mut resolver =
                |url: &str| doc::fetch_page(url, context.verbose, false, &download(context));
            info(&tree, args, &mut resolver)?
        }
        DocCommand::Fetch(args) => {
            let refresh = args.refresh;
            let mut resolver =
                |url: &str| doc::fetch_page(url, context.verbose, refresh, &download(context));
            fetch(&tree, args, &mut resolver)?
        }
        DocCommand::Search(args) => search(&tree, args, context)?,
        DocCommand::Sync(_) => unreachable!("handled before loading the catalog"),
    };
    output::result(output);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::testing::{INSTALL_BODY, tree};
    use super::*;

    #[test]
    fn search_type_values_are_explicit() {
        use clap::Parser as _;
        for value in ["catalog", "content", "code"] {
            assert!(
                crate::cli::Cli::try_parse_from([
                    "hapx", "doc", "search", "AppMask", "--type", value,
                ])
                .is_ok()
            );
        }
        for value in ["metadata", "unknown"] {
            assert!(
                crate::cli::Cli::try_parse_from([
                    "hapx", "doc", "search", "AppMask", "--type", value,
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn outline_completion_only_uses_cached_pages() {
        let tree = tree();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());

        assert!(complete_doc_path_values(&tree, "install#", &store).is_empty());

        store
            .store_page("https://example.com/install.md", INSTALL_BODY)
            .unwrap();
        assert_eq!(
            complete_doc_path_values(&tree, "install#", &store),
            ["install#1", "install#2"]
        );
    }

    #[test]
    fn doc_path_completion_offers_next_level_ids() {
        let tree = tree();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::doc_index::DocumentStore::new(directory.path().to_path_buf());

        // A numeric directory path completes to its direct children: the page
        // child by its id, the directory child by its numeric path.
        assert_eq!(
            complete_doc_path_values(&tree, "1.", &store),
            ["install", "1.2"]
        );
        assert_eq!(
            complete_doc_path_values(&tree, "1.2.", &store),
            ["immersive"]
        );
        // A page leaf completes to nothing further.
        assert!(complete_doc_path_values(&tree, "1.1", &store).is_empty());
    }
}

#[derive(Args, Debug)]
pub struct DocArgs {
    #[command(subcommand)]
    pub command: DocCommand,
}
#[derive(Subcommand, Debug)]
pub enum DocCommand {
    /// List the direct children of a documentation node
    #[command(name = "ls")]
    List(DocListArgs),
    /// Print a documentation subtree with a depth limit
    Tree(DocTreeArgs),
    /// Show details of a documentation page
    Info(DocInfoArgs),
    /// Fetch and print a documentation page body
    Fetch(DocFetchArgs),
    /// Search the catalog and locally downloaded page bodies
    Search(DocSearchArgs),
    /// Synchronize locally stored documentation
    Sync(DocSyncArgs),
}
#[derive(Args, Debug)]
pub struct DocListArgs {
    /// Reference to list: numeric path, page ID, URI, or section; the root when omitted
    #[arg(value_name = "REFERENCE", add = ArgValueCompleter::new(complete_doc_path))]
    pub reference: Option<String>,
    #[command(flatten)]
    pub json: JsonArgs,
}
#[derive(Args, Debug)]
pub struct DocTreeArgs {
    /// Subtree root reference: numeric path, page ID, URI, or section; all categories when omitted
    #[arg(value_name = "REFERENCE", add = ArgValueCompleter::new(complete_doc_path))]
    pub reference: Option<String>,
    /// Maximum levels to print, counting the subtree root as level 1; 0 means unlimited
    #[arg(short, long, default_value_t = 2)]
    pub depth: usize,
    #[command(flatten)]
    pub json: JsonArgs,
}
#[derive(Args, Debug)]
pub struct DocInfoArgs {
    /// Page or section reference: numeric path, page ID, or URI
    #[arg(value_name = "REFERENCE", add = ArgValueCompleter::new(complete_doc_path))]
    pub reference: String,
    #[command(flatten)]
    pub json: JsonArgs,
}
#[derive(Args, Debug)]
pub struct DocFetchArgs {
    /// Page or section reference: numeric path, page ID, or URI
    #[arg(value_name = "REFERENCE", add = ArgValueCompleter::new(complete_doc_path))]
    pub reference: String,
    /// Download the page again even when a local copy exists
    #[arg(long)]
    pub refresh: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum DocSearchType {
    Catalog,
    Content,
    Code,
}

#[derive(Args, Debug)]
pub struct DocSearchArgs {
    /// Search only the catalog, prose content, or code blocks; all types when omitted
    #[arg(long = "type", value_enum)]
    pub search_type: Option<DocSearchType>,
    /// Search terms matched against metadata and previously fetched page bodies
    #[arg(required = true, num_args = 1.., value_name = "QUERY")]
    pub query: Vec<String>,
    /// Maximum number of results
    #[arg(short, long, default_value_t = 10, value_parser = parse_positive_usize)]
    pub limit: usize,
    #[command(flatten)]
    pub json: JsonArgs,
}

#[derive(Args, Debug)]
pub struct DocSyncArgs {
    #[command(subcommand)]
    pub command: DocSyncCommand,
}

#[derive(Subcommand, Debug)]
pub enum DocSyncCommand {
    /// Synchronize the documentation catalog without downloading page bodies
    ///
    /// Every official collection is indexed in its own language (`cn` for
    /// `consumer/cn`), so a collection that upstream mixes with other locales
    /// still builds one unambiguous catalog.
    Catalog,
    /// Synchronize page bodies and the full-text search index
    ///
    /// The catalog is rebuilt in the collection language and validated before
    /// any body is downloaded; page ids must stay unique across it.
    Content(DocSyncContentArgs),
}

#[derive(Args, Debug)]
pub struct DocSyncContentArgs {
    /// Maximum number of concurrent page downloads
    #[arg(long, default_value_t = 8, value_parser = parse_positive_usize)]
    pub concurrency: usize,
    /// Redownload all page bodies and rebuild the full-text search index
    ///
    /// This affects only the body and index stage: the catalog is still built
    /// and validated first, and a catalog failure still stops the sync.
    #[arg(long)]
    pub force: bool,
}
