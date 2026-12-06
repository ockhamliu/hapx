//! Determinism tests: identical input, byte-identical output.
//!
//! The layout contract is stronger than "the same call twice": one renderer
//! value is used concurrently, and the same logical document assembled through
//! different construction paths must render identically.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::thread;

use hapx_format::{Doc, FormatOptions, Renderer};

fn document() -> Doc {
    let entries = (0..40).map(|index| {
        Doc::concat([
            Doc::text(format!("key{index}")),
            Doc::text(":"),
            Doc::soft_line(),
            Doc::text(format!("value{index}")),
            Doc::text(","),
        ])
    });
    Doc::concat([
        Doc::text("["),
        Doc::concat([Doc::hard_line(), Doc::concat(entries).group()]).indent(),
        Doc::hard_line(),
        Doc::text("]"),
    ])
}

fn options() -> FormatOptions {
    FormatOptions {
        line_width: 24,
        ..FormatOptions::default()
    }
}

#[test]
fn repeated_renders_are_byte_identical() {
    let document = document();
    let options = options();
    let renderer = Renderer::default();
    let baseline = renderer.render(&document, &options).expect("render").text;

    for _ in 0..100 {
        let rendered = renderer.render(&document, &options).expect("render");
        assert_eq!(rendered.text, baseline, "text changed between renders");
        assert_eq!(
            rendered.statistics,
            renderer
                .render(&document, &options)
                .expect("render")
                .statistics,
            "statistics changed between renders"
        );
    }
}

#[test]
fn concurrent_renders_are_byte_identical() {
    let renderer = Arc::new(Renderer::default());
    let document = Arc::new(document());
    let options = options();
    let baseline = renderer.render(&document, &options).expect("render").text;

    let handles: Vec<_> = (0..8)
        .map(|_| {
            let renderer = Arc::clone(&renderer);
            let document = Arc::clone(&document);
            thread::spawn(move || {
                (0..32)
                    .map(|_| renderer.render(&document, &options).expect("render").text)
                    .collect::<Vec<_>>()
            })
        })
        .collect();

    for handle in handles {
        for text in handle.join().expect("worker thread must not panic") {
            assert_eq!(text, baseline, "concurrent render diverged");
        }
    }
}

#[test]
fn assembly_path_does_not_change_the_rendered_bytes() {
    let leaves = || {
        vec![
            Doc::text("alpha"),
            Doc::soft_line(),
            Doc::text("beta"),
            Doc::hard_line(),
            Doc::text("gamma"),
        ]
    };

    let flat = Doc::concat(leaves()).group();
    let incremental = leaves()
        .into_iter()
        .fold(Doc::empty(), |accumulator, leaf| {
            Doc::concat([accumulator, leaf])
        })
        .group();
    let nested = Doc::concat([Doc::concat(leaves())]).group();

    let options = options();
    let render = |document: &Doc| {
        Renderer::default()
            .render(document, &options)
            .expect("render")
            .text
    };
    assert_eq!(render(&flat), render(&incremental));
    assert_eq!(render(&flat), render(&nested));
}

#[test]
fn ordered_iteration_is_the_only_order_that_matters() {
    // No hash container is used by the crate; this test assembles children
    // from a `BTreeMap` (sorted iteration) and from a `Vec` (insertion order)
    // with the same keys and asserts the same bytes. It documents the input
    // contract: callers own the order, the renderer never reorders.
    let entries: BTreeMap<u32, &str> = (0..8).map(|index| (index, "x")).collect();

    let from_map = Doc::concat(
        entries
            .values()
            .map(|value| Doc::concat([Doc::text("k"), Doc::text(*value), Doc::text(",")])),
    );
    let from_vec = Doc::concat(vec![
        Doc::text("kx,"),
        Doc::text("kx,"),
        Doc::text("kx,"),
        Doc::text("kx,"),
        Doc::text("kx,"),
        Doc::text("kx,"),
        Doc::text("kx,"),
        Doc::text("kx,"),
    ]);

    let options = options();
    let render = |document: &Doc| {
        Renderer::default()
            .render(document, &options)
            .expect("render")
            .text
    };
    assert_eq!(render(&from_map), render(&from_vec));
}

#[test]
fn the_renderer_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Renderer>();
    assert_send_sync::<Doc>();
    assert_send_sync::<FormatOptions>();
}
