//! The incremental text-generation accounting probe for.
//!
//! One open document is edited twice, each edit inside a different top-level
//! item, so the second incremental parse reuses every untouched subtree by
//! identity. The trees therefore keep the superseded full text alive through
//! their reused tokens, plus one item generation per edit.
//!
//! The harness owns a counting global allocator so it can print the **actually
//! retained** bytes beside what the parse cache charges:
//!
//! ```text
//! cargo run -p arkts-lsp --release --example incremental_generation_probe
//! ```
//!
//! # Measurement boundary
//!
//! `retained_bytes` is the counted-live delta from immediately before the
//! scenario to immediately after every scenario local except the returned
//! `ParseOutput` and its `FileText` has been dropped. It therefore covers the
//! parse's green tree, outline, errors, the entry's own full text and every
//! older generation the tree still reaches — **not** the `ParsedFile`,
//! `ParseKey`, lifecycle guard or the accounting call, which are created after
//! the reading. A reading that includes those wrappers is ~0.5% larger on the
//! fixture below; the two readings agree, which is the point: the bytes were
//! always retained, only the charge was missing.
//!
//! `accounted_bytes` is the cache's structural estimate for the same entry.
//! `accounted_minus_reference` compares it with a reference answer that has the
//! same outline and errors but a whole-file green tree over the entry's own
//! text, so no older generation survives; that difference is the incremental
//! generation charge the fix adds. `outline_clone_bytes` is the structural
//! noise of cloning the outline for that reference (the reference builder
//! truncates `Vec` capacities), so `accounted_minus_reference +
//! outline_clone_bytes` is the generation payload with the 25% margin.

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arkts_lsp::analysis::query::{ParseKey, ParsedFile, accounted_bytes_of};
use arkts_lsp::syntax::{
    IncrementalCounters, ParseConfig, ParseOutput, ReparseDecision, parse_file_with_config,
    reparse_after_edit,
};
use arkts_lsp::text::{ByteEdit, FileText, TextRange};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            LIVE.fetch_add(new_size, Ordering::Relaxed);
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

fn allocation(payload: usize) -> usize {
    payload + 2 * std::mem::size_of::<usize>()
}

fn with_margin(walked: usize) -> usize {
    walked + walked / 4
}

fn replace_once(text: &str, needle: &str, replacement: &str) -> (String, ByteEdit) {
    let start = text.find(needle).expect("the marker occurs once");
    let range = TextRange::new(
        (start as u32).into(),
        ((start + needle.len()) as u32).into(),
    );
    let mut next = String::with_capacity(text.len() + replacement.len());
    next.push_str(&text[..start]);
    next.push_str(replacement);
    next.push_str(&text[start + needle.len()..]);
    (next, ByteEdit::new(range, replacement.to_string()))
}

/// A reference answer with the same outline and errors but a whole-file green
/// tree over `generation`: every token reads that one generation, so no older
/// text survives.
fn without_retained_generations(
    answer: &ParseOutput,
    generation: &FileText,
    config: ParseConfig,
) -> ParseOutput {
    let mut reference = answer.clone();
    reference.green = parse_file_with_config(generation, config).green;
    reference
}

fn main() {
    let config = ParseConfig::arkts();
    let baseline = live();

    let (old_len, item1_len, item2_len, new_output, new_generation) = {
        let mut old_text = String::new();
        for index in 0..62 {
            old_text.push_str(&format!("export const value_{index} = {index};\n"));
        }
        old_text.push_str("export function first(): number {\n  return 11;\n}\n");
        old_text.push_str("export function second(): number {\n  return 22;\n}\n");

        let old_generation = FileText::from(old_text.as_str());
        let previous = parse_file_with_config(&old_generation, config);
        let counters = IncrementalCounters::new();

        let (middle_text, first_edit) = replace_once(&old_text, "return 22", "return 23");
        let first = reparse_after_edit(&counters, &previous, &old_text, &first_edit, config);
        let ReparseDecision::Incremental {
            item_range: first_item,
            ..
        } = first.decision
        else {
            panic!("first edit fell back: {:?}", first.decision);
        };

        let (new_text, second_edit) = replace_once(&middle_text, "return 11", "return 12");
        let second =
            reparse_after_edit(&counters, &first.output, &middle_text, &second_edit, config);
        let ReparseDecision::Incremental {
            item_range: second_item,
            ..
        } = second.decision
        else {
            panic!("second edit fell back: {:?}", second.decision);
        };

        let new_generation = FileText::from(new_text.as_str());
        (
            old_text.len(),
            usize::from(first_item.len()),
            usize::from(second_item.len()),
            second.output,
            new_generation,
        )
    };

    // Every local generation, string and previous output is dropped above; only
    // the tokens of `new_output` and the entry's own generation remain.
    let retained = live().saturating_sub(baseline);

    let key = ParseKey {
        path: PathBuf::from("/e1a-followup/probe.ets"),
        input_revision: Some(2),
        file_revision: Some(2),
        source_root: None,
        config,
    };
    let entry = ParsedFile::new(
        Arc::new(new_output),
        new_generation.clone(),
        Arc::new(key.clone()),
    );
    let accounted = accounted_bytes_of(&key, &entry);

    let reference = ParsedFile::new(
        Arc::new(without_retained_generations(
            &entry.output,
            &new_generation,
            config,
        )),
        new_generation.clone(),
        Arc::new(key.clone()),
    );
    let reference_accounted = accounted_bytes_of(&key, &reference);

    let clone = ParsedFile::new(
        Arc::new(entry.output.as_ref().clone()),
        new_generation,
        Arc::new(key.clone()),
    );
    let outline_clone_bytes = accounted_bytes_of(&key, &clone) as isize - accounted as isize;

    let generation_payload = allocation(old_len) + allocation(item1_len) + allocation(item2_len);
    println!(
        "phase=e1a_followup_incremental old_text={old_len} item1={item1_len} item2={item2_len} \
         retained_bytes={retained} accounted_bytes={accounted} \
         accounted_per_retained={:.3} reference_accounted={reference_accounted} \
         generation_charge={} accounted_minus_reference={} outline_clone_bytes={} \
         generation_charge_net={}",
        accounted as f64 / retained.max(1) as f64,
        with_margin(generation_payload),
        accounted as isize - reference_accounted as isize,
        outline_clone_bytes,
        (accounted as isize - reference_accounted as isize) + outline_clone_bytes,
    );
}
