//! Watcher increments for the configuration/resource surface (channel C
//! deliverable 4).
//!
//! The requirement is that a `.json` (not only `.json5`) create/change/delete
//! updates the published inputs **and** the resource index without rescanning
//! unrelated shards, and that the `ResourceIndex` revision moves.
//!
//! The observable "no rescan" counter is the recording provider:
//! `MemLoaderIo::text_reads()` / `dir_reads()` name exactly the paths the batch
//! read. A one-file change reads that file (and its parent listing) — never the
//! sibling element/media files, and never the whole resource tree. The
//! in-memory index is then re-derived from the frozen inputs only (B exposes no
//! incremental shard API); that derivation performs no IO, so it cannot rescan
//! anything.

#[path = "../../support/configuration.rs"]
mod support;

use std::path::PathBuf;

use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};
use arkts_lsp::resources::{ResourceId, ResourceKind};

fn id() -> ResourceId {
    ResourceId::new(ResourceKind::String, "app_name")
}

/// A change to one `element/*.json` re-reads that file (and its parent listing)
/// only, and the index revision moves with the new declaration.
#[test]
fn one_element_change_is_shard_local_and_moves_the_index_revision() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let before_index = host.snapshot().config().resources.revision();
    assert!(host.snapshot().config().resources.resolve(&id()).is_some());

    io.set_text(
        support::ELEMENT,
        "{\n  \"string\": [\n    { \"name\": \"app_name\", \"value\": \"Changed\" }\n  ]\n}\n",
    );
    io.clear_log();
    let report = host.apply_watched_changes(&[WatchedChange::new(
        support::ELEMENT,
        WatchedChangeKind::Changed,
    )]);

    let texts = io.text_reads();
    assert_eq!(
        texts,
        vec![PathBuf::from(support::ELEMENT)],
        "exactly the changed file is read, not an unrelated shard: {texts:?}"
    );
    assert!(
        !texts.contains(&PathBuf::from(support::ELEMENT_DARK))
            && !texts.contains(&PathBuf::from(support::ELEMENT_DRAFT))
            && !texts.contains(&PathBuf::from(support::MEDIA)),
        "no sibling shard is re-read"
    );
    assert!(
        io.dir_reads().len() <= 3,
        "the file's parent listing and the two install-root observations  \
         needs (they prove the dependency facts), never a sibling element shard: {:?}",
        io.dir_reads()
    );
    assert!(
        report.load.provider_reads() <= 4,
        "the file, its parent listing and  two install-root observations: {:?}",
        report.load
    );

    let after = host.snapshot();
    let index = &after.config().resources;
    assert!(
        index.revision() > before_index,
        "the resource index revision must move"
    );
    let text = index
        .text_of(&PathBuf::from(support::ELEMENT))
        .unwrap_or("");
    assert!(text.contains("Changed"), "{text}");
}

/// A created `.json` shard is observed and joins the index; a deleted one
/// leaves it — both with their own revision move.
#[test]
fn creating_and_deleting_a_resource_shard_updates_the_index() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let new_file = "/c/routing/entry/src/main/resources/base/element/color.json";
    let new_id = ResourceId::new(ResourceKind::Color, "brand");

    // Create.
    let before_create = host.snapshot().config().resources.revision();
    io.add_file(
        new_file,
        "{\n  \"color\": [\n    { \"name\": \"brand\", \"value\": \"#FF0000\" }\n  ]\n}\n",
    );
    io.clear_log();
    host.apply_watched_changes(&[WatchedChange::new(new_file, WatchedChangeKind::Created)]);
    assert!(
        io.text_reads().contains(&PathBuf::from(new_file)),
        "the created file is read: {:?}",
        io.text_reads()
    );
    assert!(
        host.snapshot()
            .config()
            .resources
            .resolve(&new_id)
            .is_some()
    );
    assert!(host.snapshot().config().resources.revision() > before_create);

    // Delete.
    let before_delete = host.snapshot().config().resources.revision();
    io.remove(new_file);
    io.clear_log();
    host.apply_watched_changes(&[WatchedChange::new(new_file, WatchedChangeKind::Deleted)]);
    assert!(
        host.snapshot()
            .config()
            .resources
            .resolve(&new_id)
            .is_none(),
        "the deleted declaration leaves the index"
    );
    assert!(host.snapshot().config().resources.revision() > before_delete);
}

/// A `.json5` manifest change is still project rediscovery (by path name), and
/// the published input moves with it. The resource index follows the new
/// published state.
#[test]
fn a_json5_manifest_change_rediscovers_the_project() {
    let io = support::io();
    let mut host = support::host(io.clone());
    let manifest = "/c/routing/entry/build-profile.json5";
    io.set_text(manifest, "{\n  \"apiType\": \"fa\"\n}\n");
    io.clear_log();
    let report =
        host.apply_watched_changes(&[WatchedChange::new(manifest, WatchedChangeKind::Changed)]);
    assert!(report.manifest, "manifest handling is by path name");
    assert!(
        io.text_reads().contains(&PathBuf::from(manifest)),
        "the changed manifest is re-read: {:?}",
        io.text_reads()
    );
    // The published input is the new text.
    let text = host
        .snapshot()
        .text_for_path(std::path::Path::new(manifest))
        .expect("the manifest is published");
    assert!(text.contains("fa"), "{text}");
}
