use anyhow::Result;

use crate::output;
use crate::{context::Context, doc::DocTree};

use super::{DocSyncArgs, DocSyncCommand, DocSyncContentArgs};

pub(super) fn load_catalog(context: &Context) -> Result<DocTree> {
    let fetch = |url: &str, verbose: bool| context.fetch_text(url, verbose);
    let mut progress = None;
    let result = crate::doc_index::load_or_sync_catalog(context.verbose, &fetch, || {
        progress = Some(output::Progress::spinner(
            context,
            output::ProgressStatus::Fetching,
            "documentation catalog",
        ));
    });
    if let Some(progress) = progress {
        match &result {
            Ok(tree) => progress.finish(
                output::Status::Updated,
                format!(
                    "documentation catalog ({} categories)",
                    tree.categories.len()
                ),
            ),
            Err(_) => progress.clear(),
        }
    }
    result
}

pub(super) fn sync(args: DocSyncArgs, context: &Context) -> Result<()> {
    match args.command {
        DocSyncCommand::Catalog => {
            let fetch = |url: &str, verbose: bool| context.fetch_text(url, verbose);
            let categories = crate::doc_index::update_catalog(context.verbose, &fetch)?;
            output::status(
                context,
                output::Status::Updated,
                format!("documentation catalog ({categories} categories)"),
            );
            Ok(())
        }
        DocSyncCommand::Content(args) => sync_content(args, context),
    }
}

fn sync_content(args: DocSyncContentArgs, context: &Context) -> Result<()> {
    let progress = output::Progress::spinner(
        context,
        output::ProgressStatus::Starting,
        "documentation content sync",
    );
    let mut report = |event| match event {
        crate::doc_index::SyncProgress::Catalog => progress.set_spinner(
            output::ProgressStatus::Fetching,
            "latest documentation catalog",
        ),
        crate::doc_index::SyncProgress::Pages { completed, total } => progress.set_progress(
            output::ProgressStatus::Fetching,
            "documentation pages",
            completed as u64,
            total as u64,
        ),
        crate::doc_index::SyncProgress::Index { completed, total } => progress.set_progress(
            output::ProgressStatus::Indexing,
            "changed documentation pages",
            completed as u64,
            total as u64,
        ),
        crate::doc_index::SyncProgress::Compacting => progress.set_spinner(
            output::ProgressStatus::Indexing,
            "and compacting documentation",
        ),
    };
    let fetch = |url: &str, verbose: bool| context.fetch_text(url, verbose);
    let result = crate::doc_index::sync_content(
        context.verbose,
        args.concurrency,
        args.force,
        &mut report,
        &fetch,
    );
    match result {
        Ok((categories, summary)) => {
            progress.finish(
                output::Status::Finished,
                format!(
                    "documentation content sync ({categories} categories, downloaded {}, reused {}, indexed {}; added {}, updated {}, removed {}, missing {})",
                    summary.downloaded,
                    summary.reused,
                    summary.indexed,
                    summary.added,
                    summary.updated,
                    summary.removed,
                    summary.missing
                ),
            );
            Ok(())
        }
        Err(error) => {
            progress.clear();
            Err(error)
        }
    }
}
